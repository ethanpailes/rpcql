//! Cross-crate differential parity tests between `rpcql-interp` and the SQL backends
//! (`rpcql-sqlite`, `rpcql-pg` against live PostgreSQL 19, and `rpcql-mysql` against live
//! MariaDB 11.8 for `mariadb` and live MySQL 8.4 for `mysql`).
//!
//! Server lifecycle:
//! - Lazily starts ephemeral `podman` containers on loopback ephemeral ports (`127.0.0.1::...`)
//!   with `--tmpfs` data directories using `OnceLock`, and removes them via `podman rm -f` in an
//!   `atexit` hook (including on non-zero exit).
//! - Default images (overridable via `RPCQL_IX_{PG,MARIADB,MYSQL}_IMAGE`):
//!   - PostgreSQL: `docker.io/library/postgres:19`
//!   - MariaDB: `docker.io/library/mariadb:11.8`
//!   - MySQL: `docker.io/library/mysql:8.4`
//! - Override with `RPCQL_IX_PG_URL` / `RPCQL_IX_MARIADB_URL` / `RPCQL_IX_MYSQL_URL` to reuse
//!   externally started servers.
//! - If `podman` is unavailable or an image is not cached locally (and no URL override is set),
//!   tests requiring that server print a notice to stderr and skip cleanly so
//!   `cargo test --offline --workspace` stays offline-safe.

use mysql::prelude::*;
use rpcql_core::{
    Dialect, HostRuntime, Literal, ParamShape, RecordType, RelGraph, RelId, RelNode, RelNodeKind,
    RowId, ScalarIr, ScalarIrKind, ScalarType, Type,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_mysql::{
    MYSQL_INTROSPECT_SQL, MariadbDialect, MysqlColumnInfo, MysqlDialect, MysqlPlanner,
    MysqlRuntime, MysqlScalar, verify_module_mysql_schema,
};
use rpcql_pg::{
    PG_INTROSPECT_SQL, PgColumnInfo, PgDialect, PgRuntime, PgScalar, verify_module_pg_schema,
};
use rpcql_sqlite::{SqliteDialect, SqliteRuntime, SqliteScalar};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_PG_IMAGE: &str = "docker.io/library/postgres:19";
const DEFAULT_MARIADB_IMAGE: &str = "docker.io/library/mariadb:11.8";
const DEFAULT_MYSQL_IMAGE: &str = "docker.io/library/mysql:8.4";

static CASE_SEQ: AtomicU64 = AtomicU64::new(0);
static ATEXIT_ONCE: Once = Once::new();
static PODMAN_OK: OnceLock<bool> = OnceLock::new();
static PG_SERVER: OnceLock<Option<DbServer>> = OnceLock::new();
static MARIA_SERVER: OnceLock<Option<DbServer>> = OnceLock::new();
static MYSQL_SERVER: OnceLock<Option<DbServer>> = OnceLock::new();

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
}

fn stop_container(cell: &OnceLock<Option<DbServer>>, sql_shutdown: bool) {
    if let Some(Some(server)) = cell.get()
        && let Some(container) = &server.container
    {
        if sql_shutdown
            && let Ok(opts) = mysql::Opts::from_url(&server.url)
            && let Ok(mut conn) = mysql::Conn::new(opts)
        {
            let _ = conn.query_drop("SHUTDOWN");
            drop(conn);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && container_running(container) {
                thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = Command::new("podman")
            .args(["rm", "-f", "-t", "0", container])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

extern "C" fn cleanup_ephemeral_servers() {
    stop_container(&PG_SERVER, false);
    stop_container(&MARIA_SERVER, true);
    stop_container(&MYSQL_SERVER, true);
}

fn register_atexit() {
    ATEXIT_ONCE.call_once(|| unsafe {
        atexit(cleanup_ephemeral_servers);
    });
}

struct DbServer {
    url: String,
    container: Option<String>,
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let seq = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        Self(unique_temp_dir(prefix))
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

fn podman_available() -> bool {
    *PODMAN_OK.get_or_init(|| {
        Command::new("podman")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn container_running(name: &str) -> bool {
    Command::new("podman")
        .args(["inspect", "-f", "{{.State.Running}}", name])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

fn container_logs(name: &str) -> String {
    Command::new("podman")
        .args(["logs", name])
        .output()
        .map(|o| {
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )
        })
        .unwrap_or_default()
}

fn start_podman_db(
    label: &str,
    slug: &str,
    url_env: &str,
    image_env: &str,
    default_image: &str,
    container_port: u16,
    podman_args: &[&str],
    env_vars: &[(&str, &str)],
    extra_args: &[&str],
    timeout: Duration,
    build_url: impl Fn(u16) -> String,
    is_ready: impl Fn(&str) -> bool,
) -> Option<DbServer> {
    if let Ok(url) = std::env::var(url_env)
        && !url.is_empty()
    {
        return Some(DbServer {
            url,
            container: None,
        });
    }
    let image = std::env::var(image_env)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_image.to_string());

    if !podman_available() {
        eprintln!("skipping {label} parity checks: podman unavailable and {url_env} unset");
        return None;
    }
    let has_image = Command::new("podman")
        .args(["image", "exists", &image])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_image {
        eprintln!(
            "skipping {label} parity checks: image {image} not pulled and {url_env} unset (run: podman pull {image})"
        );
        return None;
    }

    register_atexit();
    let seq = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("rpcql-ix-{slug}-{}-{seq}", std::process::id());
    let mut cmd = Command::new("podman");
    cmd.args([
        "run",
        "-d",
        "--pull=never",
        "--name",
        &name,
        "-p",
        &format!("127.0.0.1::{container_port}"),
    ]);
    cmd.args(podman_args);
    for (k, v) in env_vars {
        cmd.args(["-e", &format!("{k}={v}")]);
    }
    cmd.arg(&image);
    cmd.args(extra_args);
    let run_out = cmd.output().expect("spawn podman run");
    if !run_out.status.success() {
        panic!(
            "podman run for {label} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run_out.stdout),
            String::from_utf8_lossy(&run_out.stderr)
        );
    }

    let port_out = Command::new("podman")
        .args(["port", &name, &format!("{container_port}/tcp")])
        .output()
        .expect("spawn podman port");
    let host_port: u16 = String::from_utf8_lossy(&port_out.stdout)
        .lines()
        .next()
        .and_then(|line| line.trim().rsplit(':').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| {
            let logs = container_logs(&name);
            let _ = Command::new("podman").args(["rm", "-f", "-t", "0", &name]).status();
            panic!(
                "failed to resolve host port for {label}: stdout={:?} stderr={:?}\nlogs:\n{logs}",
                String::from_utf8_lossy(&port_out.stdout),
                String::from_utf8_lossy(&port_out.stderr)
            );
        });

    let url = build_url(host_port);
    let deadline = Instant::now() + timeout;
    loop {
        if is_ready(&url) {
            break;
        }
        if !container_running(&name) {
            let logs = container_logs(&name);
            let _ = Command::new("podman").args(["rm", "-f", "-t", "0", &name]).status();
            panic!("{label} container exited prematurely:\n{logs}");
        }
        if Instant::now() >= deadline {
            let logs = container_logs(&name);
            let _ = Command::new("podman").args(["rm", "-f", "-t", "0", &name]).status();
            panic!("timed out waiting for {label} on 127.0.0.1:{host_port}:\n{logs}");
        }
        thread::sleep(Duration::from_millis(100));
    }

    Some(DbServer {
        url,
        container: Some(name),
    })
}

fn pg_url() -> Option<&'static str> {
    PG_SERVER
        .get_or_init(|| {
            start_podman_db(
                "PostgreSQL",
                "pg",
                "RPCQL_IX_PG_URL",
                "RPCQL_IX_PG_IMAGE",
                DEFAULT_PG_IMAGE,
                5432,
                &["--tmpfs", "/var/lib/postgresql:rw,noexec,nosuid"],
                &[
                    ("POSTGRES_HOST_AUTH_METHOD", "trust"),
                    ("POSTGRES_USER", "postgres"),
                    ("POSTGRES_DB", "postgres"),
                    (
                        "POSTGRES_INITDB_ARGS",
                        "--no-sync --encoding=UTF8 --locale=C.UTF-8",
                    ),
                ],
                &[
                    "-c",
                    "fsync=off",
                    "-c",
                    "synchronous_commit=off",
                    "-c",
                    "full_page_writes=off",
                    "-c",
                    "max_connections=64",
                ],
                Duration::from_secs(30),
                |port| format!("postgres://postgres@127.0.0.1:{port}/postgres"),
                |url| {
                    postgres::Client::connect(url, postgres::NoTls)
                        .and_then(|mut c| c.simple_query("SELECT 1"))
                        .is_ok()
                },
            )
        })
        .as_ref()
        .map(|s| s.url.as_str())
}

fn maria_url() -> Option<&'static str> {
    MARIA_SERVER
        .get_or_init(|| {
            let boot = concat!(
                "set -e; ",
                "mkdir -p /var/lib/mysql /run/mysqld; ",
                "chown -R mysql:mysql /var/lib/mysql /run/mysqld; ",
                "mariadb-install-db --user=mysql --datadir=/var/lib/mysql ",
                "--auth-root-authentication-method=normal --skip-test-db >/dev/null; ",
                "printf \"%s\\n\" ",
                "\"CREATE USER IF NOT EXISTS 'root'@'%' IDENTIFIED BY '';\" ",
                "\"GRANT ALL PRIVILEGES ON *.* TO 'root'@'%' WITH GRANT OPTION;\" ",
                "\"FLUSH PRIVILEGES;\" >/run/mysqld/init.sql; ",
                "chown mysql:mysql /run/mysqld/init.sql; ",
                "exec mariadbd --user=mysql --datadir=/var/lib/mysql ",
                "--socket=/run/mysqld/mysqld.sock --bind-address=0.0.0.0 --port=3306 ",
                "--skip-name-resolve --character-set-server=utf8mb4 ",
                "--innodb-use-native-aio=0 --innodb-flush-log-at-trx-commit=0 ",
                "--innodb-buffer-pool-size=16M --max-connections=64 --skip-log-bin ",
                "--init-file=/run/mysqld/init.sql"
            );
            start_podman_db(
                "MariaDB",
                "maria",
                "RPCQL_IX_MARIADB_URL",
                "RPCQL_IX_MARIADB_IMAGE",
                DEFAULT_MARIADB_IMAGE,
                3306,
                &[
                    "--tmpfs",
                    "/var/lib/mysql:rw,noexec,nosuid",
                    "--tmpfs",
                    "/run/mysqld:rw,noexec,nosuid",
                    "--entrypoint",
                    "bash",
                ],
                &[],
                &["-c", boot],
                Duration::from_secs(45),
                |port| format!("mysql://root@127.0.0.1:{port}/mysql"),
                |url| {
                    mysql::Conn::new(mysql::Opts::from_url(url).unwrap())
                        .and_then(|mut c| c.query_drop("SELECT 1"))
                        .is_ok()
                },
            )
        })
        .as_ref()
        .map(|s| s.url.as_str())
}

fn mysql_url() -> Option<&'static str> {
    MYSQL_SERVER
        .get_or_init(|| {
            start_podman_db(
                "MySQL",
                "mysql",
                "RPCQL_IX_MYSQL_URL",
                "RPCQL_IX_MYSQL_IMAGE",
                DEFAULT_MYSQL_IMAGE,
                3306,
                &["--tmpfs", "/var/lib/mysql:rw,noexec,nosuid"],
                &[("MYSQL_ALLOW_EMPTY_PASSWORD", "1")],
                &[
                    "--skip-name-resolve",
                    "--character-set-server=utf8mb4",
                    "--innodb-flush-log-at-trx-commit=0",
                    "--innodb-buffer-pool-size=16M",
                    "--max-connections=64",
                    "--skip-log-bin",
                ],
                Duration::from_secs(60),
                |port| format!("mysql://root@127.0.0.1:{port}/mysql"),
                |url| {
                    mysql::Conn::new(mysql::Opts::from_url(url).unwrap())
                        .and_then(|mut c| c.query_drop("SELECT 1"))
                        .is_ok()
                },
            )
        })
        .as_ref()
        .map(|s| s.url.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Sqlite,
    Postgres,
    Mariadb,
    Mysql,
}

impl Backend {
    const ALL: [Self; 4] = [Self::Sqlite, Self::Postgres, Self::Mariadb, Self::Mysql];

    fn name(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mariadb => "mariadb",
            Self::Mysql => "mysql",
        }
    }

    fn float_ty(self) -> &'static str {
        match self {
            Self::Sqlite => "real",
            Self::Postgres | Self::Mariadb | Self::Mysql => "float8",
        }
    }

    fn blob_ty(self) -> &'static str {
        match self {
            Self::Sqlite | Self::Mariadb | Self::Mysql => "blob",
            Self::Postgres => "bytea",
        }
    }

    fn substitute_types(self, src: &str) -> String {
        src.replace("__FLOAT__", self.float_ty())
            .replace("__BLOB__", self.blob_ty())
    }

    fn db_url(self) -> Option<&'static str> {
        match self {
            Self::Sqlite => Some(":memory:"),
            Self::Postgres => pg_url(),
            Self::Mariadb => maria_url(),
            Self::Mysql => mysql_url(),
        }
    }
}

struct CliRun {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_suite_cli(backend: Backend, ddl: &str, source: &str, filter: Option<&str>) -> Option<CliRun> {
    let url = backend.db_url()?;
    let dir = TempDir::new(&format!("rpcql_ix_suite_{}", backend.name()));
    let ddl_path = dir.path().join("schema.sql");
    let src_path = dir.path().join("queries.rpcql");
    fs::write(&ddl_path, ddl).unwrap();
    fs::write(&src_path, backend.substitute_types(source)).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rpcqlc"));
    cmd.args([
        "test",
        src_path.to_str().unwrap(),
        "--dialect",
        backend.name(),
        "--ddl",
        ddl_path.to_str().unwrap(),
    ]);
    if backend != Backend::Sqlite {
        cmd.args(["--db-url", url]);
    }
    if let Some(f) = filter {
        cmd.args(["--filter", f]);
    }
    let out = cmd.output().expect("run rpcqlc test");
    Some(CliRun {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn assert_suite_passes_on(backends: &[Backend], ddl: &str, source: &str) {
    assert_suite_passes_ddl_map(backends, |_| ddl, source);
}

fn assert_suite_passes_ddl_map<'a>(
    backends: &[Backend],
    ddl_for: impl Fn(Backend) -> &'a str,
    source: &str,
) {
    let mut failures = Vec::new();
    for &b in backends {
        let Some(res) = run_suite_cli(b, ddl_for(b), source, None) else {
            continue;
        };
        if !res.success {
            failures.push(format!(
                "[{}] suite failed:\n--- stdout ---\n{}\n--- stderr ---\n{}",
                b.name(),
                res.stdout.trim_end(),
                res.stderr.trim_end()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

fn run_compile_only(backend: Backend, ddl: &str, source: &str) -> Result<(), String> {
    let src = backend.substitute_types(source);
    let dialect: &dyn Dialect = match backend {
        Backend::Sqlite => &SqliteDialect,
        Backend::Postgres => &PgDialect,
        Backend::Mariadb => &MariadbDialect,
        Backend::Mysql => &MysqlDialect,
    };
    let catalog = dialect.load_schema_ddl(ddl).map_err(|e| e.to_string())?;
    rpcql_compiler::compile(&src, &catalog, dialect)
        .map(|_| ())
        .map_err(|ds| {
            ds.iter()
                .map(|d| d.format(&src))
                .collect::<Vec<_>>()
                .join("\n")
        })
}

struct PgSchemaGuard {
    url: String,
    schema: String,
}

impl PgSchemaGuard {
    fn new(ddl: &str) -> Option<Self> {
        let url = pg_url()?.to_string();
        let seq = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let schema = format!("ix_pg_{}_{seq}", std::process::id());
        let mut c = postgres::Client::connect(&url, postgres::NoTls).expect("pg connect");
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; SET search_path TO \"{schema}\"; {ddl}"
        ))
        .expect("pg create schema & ddl");
        Some(Self { url, schema })
    }

    fn connect(&self) -> postgres::Client {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).expect("pg connect");
        c.batch_execute(&format!("SET search_path TO \"{}\";", self.schema))
            .expect("pg set search_path");
        c
    }
}

impl Drop for PgSchemaGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ =
                c.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE;", self.schema));
        }
    }
}

struct MariaDbGuard {
    url: String,
    db: String,
}

impl MariaDbGuard {
    fn new(ddl_stmts: &[&str]) -> Option<Self> {
        let url = maria_url()?.to_string();
        let seq = CASE_SEQ.fetch_add(1, Ordering::Relaxed);
        let db = format!("ix_my_{}_{seq}", std::process::id());
        let mut c = mysql::Conn::new(mysql::Opts::from_url(&url).unwrap()).expect("maria connect");
        c.query_drop(format!("CREATE DATABASE `{db}`"))
            .expect("maria create db");
        c.query_drop(format!("USE `{db}`")).expect("maria use db");
        for stmt in ddl_stmts {
            c.query_drop(*stmt).expect("maria ddl");
        }
        Some(Self { url, db })
    }

    fn connect(&self) -> mysql::Conn {
        let mut c = mysql::Conn::new(mysql::Opts::from_url(&self.url).unwrap()).expect("maria connect");
        c.query_drop(format!("USE `{}`", self.db))
            .expect("maria use db");
        c
    }
}

impl Drop for MariaDbGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = mysql::Conn::new(mysql::Opts::from_url(&self.url).unwrap()) {
            let _ = c.query_drop(format!("DROP DATABASE IF EXISTS `{}`", self.db));
        }
    }
}

// ============================================================================
// 3VL / unknown / == / != / ?? / in_list & in_param
// ============================================================================

#[test]
fn parity_three_valued_logic_script_and_query() {
    let ddl = "CREATE TABLE flags (id BIGINT PRIMARY KEY, a BOOLEAN, b BOOLEAN, n BIGINT);";
    let src = r#"
import schema::flags;

query kleene() {
    flags.sort(:id asc).map(\r -> {
        id: r.id,
        and_ab: r.a && r.b,
        or_ab: r.a || r.b,
        not_a: !r.a,
        eq_ab: r.a == r.b,
        ne_ab: r.a != r.b,
        unk_a: is_unknown(r.a),
        unk_id: is_unknown(r.id),
        coal: r.n ?? -1,
        branch: if r.a { 10 } else { 20 },
    })
}

query filter_true() {
    flags.filter(\r -> r.a == true).sort(:id asc).map(\r -> { id: r.id })
}

query filter_not_true() {
    flags.filter(\r -> !(r.a == true)).sort(:id asc).map(\r -> { id: r.id })
}

query filter_eq_self() {
    flags.filter(\r -> r.a == r.b).sort(:id asc).map(\r -> { id: r.id })
}

suite s {
    db d {
        flags {
            { id: 1, a: true,    b: true,    n: 5 },
            { id: 2, a: true,    b: false,   n: unknown },
            { id: 3, a: true,    b: unknown, n: 0 },
            { id: 4, a: false,   b: true,    n: unknown },
            { id: 5, a: false,   b: false,   n: -3 },
            { id: 6, a: false,   b: unknown, n: 7 },
            { id: 7, a: unknown, b: true,    n: unknown },
            { id: 8, a: unknown, b: false,   n: 9 },
            { id: 9, a: unknown, b: unknown, n: unknown },
        }
    }

    test truth_table_and_filters() using d {
        let rows = kleene();
        assert_eq(rows, [
            { id: 1, and_ab: true,    or_ab: true,    not_a: false,   eq_ab: true,    ne_ab: false,   unk_a: false, unk_id: false, coal: 5,  branch: 10 },
            { id: 2, and_ab: false,   or_ab: true,    not_a: false,   eq_ab: false,   ne_ab: true,    unk_a: false, unk_id: false, coal: -1, branch: 10 },
            { id: 3, and_ab: unknown, or_ab: true,    not_a: false,   eq_ab: unknown, ne_ab: unknown, unk_a: false, unk_id: false, coal: 0,  branch: 10 },
            { id: 4, and_ab: false,   or_ab: true,    not_a: true,    eq_ab: false,   ne_ab: true,    unk_a: false, unk_id: false, coal: -1, branch: 20 },
            { id: 5, and_ab: false,   or_ab: false,   not_a: true,    eq_ab: true,    ne_ab: false,   unk_a: false, unk_id: false, coal: -3, branch: 20 },
            { id: 6, and_ab: false,   or_ab: unknown, not_a: true,    eq_ab: unknown, ne_ab: unknown, unk_a: false, unk_id: false, coal: 7,  branch: 20 },
            { id: 7, and_ab: unknown, or_ab: true,    not_a: unknown, eq_ab: unknown, ne_ab: unknown, unk_a: true,  unk_id: false, coal: -1, branch: 20 },
            { id: 8, and_ab: false,   or_ab: unknown, not_a: unknown, eq_ab: unknown, ne_ab: unknown, unk_a: true,  unk_id: false, coal: 9,  branch: 20 },
            { id: 9, and_ab: unknown, or_ab: unknown, not_a: unknown, eq_ab: unknown, ne_ab: unknown, unk_a: true,  unk_id: false, coal: -1, branch: 20 },
        ]);
        // Compare query 3VL directly against script-phase 3VL.
        let t: Maybe<bool> = true;
        let f: Maybe<bool> = false;
        let u: Maybe<bool> = unknown;
        assert_eq(t && u, unknown);
        assert_eq(f && u, false);
        assert_eq(t || u, true);
        assert_eq(f || u, unknown);
        assert_eq(u == u, unknown);
        assert_eq(u != u, unknown);
        assert_eq(!u, unknown);
        assert_eq(filter_true(), [{ id: 1 }, { id: 2 }, { id: 3 }]);
        assert_eq(filter_not_true(), [{ id: 4 }, { id: 5 }, { id: 6 }]);
        assert_eq(filter_eq_self(), [{ id: 1 }, { id: 5 }]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_in_list_and_in_param_with_unknown() {
    let ddl = "CREATE TABLE nums (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);";
    let src = r#"
import schema::nums;

query in_inline_lit() {
    nums.sort(:id asc).map(\r -> {
        id: r.id,
        empty: r.v in [],
        no_unk: r.v in [1, 2],
        not_no_unk: !(r.v in [1, 2]),
        with_unk: r.v in [1, (unknown : Maybe<int>)],
        not_with_unk: !(r.v in [1, (unknown : Maybe<int>)]),
        only_unk: r.v in [(unknown : Maybe<int>)],
    })
}

query in_captured(xs: List<Maybe<int>>) {
    nums.sort(:id asc).map(\r -> {
        id: r.id,
        pos: r.v in xs,
        neg: !(r.v in xs),
    })
}

query filter_not_in(xs: List<Maybe<int>>) {
    nums.filter(\r -> !(r.v in xs)).sort(:id asc).map(\r -> { id: r.id })
}

query in_text_param(xs: List<Maybe<text>>) {
    nums.filter(\r -> r.s in xs).sort(:id asc).map(\r -> { id: r.id })
}

suite s {
    db d {
        nums {
            { id: 1, v: 1,       s: "NULL" },
            { id: 2, v: 2,       s: "" },
            { id: 3, v: 3,       s: "a,b" },
            { id: 4, v: unknown, s: unknown },
            { id: 5, v: 1,       s: "{}" },
            { id: 6, v: 2,       s: "a\"b\\c" },
        }
    }

    test inline_and_captured_match_script() using d {
        let xs: List<Maybe<int>> = [1, unknown];
        assert_eq(in_inline_lit(), [
            { id: 1, empty: false, no_unk: true,    not_no_unk: false,   with_unk: true,    not_with_unk: false,   only_unk: unknown },
            { id: 2, empty: false, no_unk: true,    not_no_unk: false,   with_unk: unknown, not_with_unk: unknown, only_unk: unknown },
            { id: 3, empty: false, no_unk: false,   not_no_unk: true,    with_unk: unknown, not_with_unk: unknown, only_unk: unknown },
            { id: 4, empty: false, no_unk: unknown, not_no_unk: unknown, with_unk: unknown, not_with_unk: unknown, only_unk: unknown },
            { id: 5, empty: false, no_unk: true,    not_no_unk: false,   with_unk: true,    not_with_unk: false,   only_unk: unknown },
            { id: 6, empty: false, no_unk: true,    not_no_unk: false,   with_unk: unknown, not_with_unk: unknown, only_unk: unknown },
        ]);
        assert_eq(in_captured(xs), [
            { id: 1, pos: true,    neg: false },
            { id: 2, pos: unknown, neg: unknown },
            { id: 3, pos: unknown, neg: unknown },
            { id: 4, pos: unknown, neg: unknown },
            { id: 5, pos: true,    neg: false },
            { id: 6, pos: unknown, neg: unknown },
        ]);
        let empty_xs: List<Maybe<int>> = [];
        assert_eq(len(filter_not_in(empty_xs)), 6);
        assert_eq(filter_not_in([1, 2]), [{ id: 3 }]);
        assert_eq(filter_not_in([1, unknown]), []);

        // Script-phase `in` parity.
        let one: Maybe<int> = 1;
        let two: Maybe<int> = 2;
        let unk: Maybe<int> = unknown;
        assert_eq(one in xs, true);
        assert_eq(two in xs, unknown);
        assert_eq(unk in xs, unknown);
        assert_eq(unk in empty_xs, false);
        assert_eq(!(two in xs), unknown);

        // Text list params with PG array metacharacters.
        assert_eq(in_text_param([unknown]), []);
        assert_eq(in_text_param(["NULL"]), [{ id: 1 }]);
        assert_eq(in_text_param([""]), [{ id: 2 }]);
        assert_eq(in_text_param(["a,b", "{}", "a\"b\\c", unknown]), [{ id: 3 }, { id: 5 }, { id: 6 }]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_in_param_bool_and_float_lists() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, b BOOLEAN, f DOUBLE PRECISION);";
    let src = r#"
import schema::t;

query in_b(xs: List<Maybe<bool>>) {
    t.sort(:id asc).map(\r -> { id: r.id, m: r.b in xs })
}

query in_f(xs: List<Maybe<__FLOAT__>>) {
    t.sort(:id asc).map(\r -> { id: r.id, m: r.f in xs })
}

suite s {
    db d {
        t {
            { id: 1, b: true,    f: 1.5 },
            { id: 2, b: false,   f: -0.0 },
            { id: 3, b: unknown, f: unknown },
        }
    }

    test bool_and_float_in_param() using d {
        assert_eq(in_b([true, unknown]), [
            { id: 1, m: true },
            { id: 2, m: unknown },
            { id: 3, m: unknown },
        ]);
        assert_eq(in_f([0.0, unknown]), [
            { id: 1, m: unknown },
            { id: 2, m: true },
            { id: 3, m: unknown },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_pg_bytea_in_param_list() {
    let ddl = "CREATE TABLE b (id BIGINT PRIMARY KEY, data BYTEA NOT NULL);";
    let src = r#"
import schema::b;

query find(xs: List<Maybe<bytea>>) {
    b.filter(\r -> r.data in xs).sort(:id asc).map(\r -> { id: r.id })
}

suite s {
    db d {
        b {
            { id: 1, data: cast("hi", bytea) },
            { id: 2, data: cast("", bytea) },
        }
    }

    test bytea_in_param() using d {
        assert_eq(find([cast("hi", bytea), unknown, cast("", bytea)]), [{ id: 1 }, { id: 2 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

// ============================================================================
// sort null ordering, distinct + limit/offset
// ============================================================================

#[test]
fn parity_sort_null_ordering_and_pagination() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, k BIGINT, grp TEXT);";
    let src = r#"
import schema::items;

query s_asc_def() { items.sort(:k asc, :id asc).map(\r -> { id: r.id }) }
query s_desc_def() { items.sort(:k desc, :id asc).map(\r -> { id: r.id }) }
query s_asc_first() { items.sort(:k asc unknowns_first, :id asc).map(\r -> { id: r.id }) }
query s_desc_last() { items.sort(:k desc unknowns_last, :id asc).map(\r -> { id: r.id }) }
query s_multi() { items.sort(:grp asc unknowns_first, :k desc unknowns_last, :id asc).map(\r -> { id: r.id }) }
query off_then_lim() { items.sort(:id asc).offset(1).limit(3).map(\r -> { id: r.id }) }
query lim_then_off() { items.sort(:id asc).limit(3).offset(1).map(\r -> { id: r.id }) }
query off_only() { items.sort(:id asc).offset(3).map(\r -> { id: r.id }) }
query lim_zero() { items.sort(:id asc).limit(0).map(\r -> { id: r.id }) }
query off_past() { items.sort(:id asc).offset(50).map(\r -> { id: r.id }) }
query nested_page() { items.sort(:id desc).limit(4).offset(1).limit(2).map(\r -> { id: r.id }) }
query distinct_grps() {
    items.map(\r -> { grp: r.grp }).distinct().sort(:grp asc unknowns_last).limit(2).offset(1)
}
query distinct_all_grps() {
    items.map(\r -> { grp: r.grp }).distinct().sort(:grp asc unknowns_first)
}

suite s {
    db d {
        items {
            { id: 1, k: 20,      grp: "b" },
            { id: 2, k: unknown, grp: "a" },
            { id: 3, k: 10,      grp: "a" },
            { id: 4, k: unknown, grp: unknown },
            { id: 5, k: 10,      grp: unknown },
        }
    }

    test ordering_and_paging() using d {
        assert_eq(s_asc_def(),   [{ id: 3 }, { id: 5 }, { id: 1 }, { id: 2 }, { id: 4 }]);
        assert_eq(s_desc_def(),  [{ id: 2 }, { id: 4 }, { id: 1 }, { id: 3 }, { id: 5 }]);
        assert_eq(s_asc_first(), [{ id: 2 }, { id: 4 }, { id: 3 }, { id: 5 }, { id: 1 }]);
        assert_eq(s_desc_last(), [{ id: 1 }, { id: 3 }, { id: 5 }, { id: 2 }, { id: 4 }]);
        assert_eq(s_multi(),     [{ id: 5 }, { id: 4 }, { id: 3 }, { id: 2 }, { id: 1 }]);
        assert_eq(off_then_lim(), [{ id: 2 }, { id: 3 }, { id: 4 }]);
        assert_eq(lim_then_off(), [{ id: 2 }, { id: 3 }]);
        assert_eq(off_only(), [{ id: 4 }, { id: 5 }]);
        assert_eq(lim_zero(), []);
        assert_eq(off_past(), []);
        assert_eq(nested_page(), [{ id: 4 }, { id: 3 }]);
        assert_eq(distinct_all_grps(), [{ grp: unknown }, { grp: "a" }, { grp: "b" }]);
        assert_eq(distinct_grps(), [{ grp: "b" }]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn bug_sqlite_and_mysql_distinct_before_map_prunes_columns() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, grp TEXT NOT NULL);";
    let src = r#"
import schema::items;

query distinct_then_map() {
    items.distinct().map(\r -> { grp: r.grp }).sort(:grp asc)
}

suite s {
    db d {
        items {
            { id: 1, grp: "a" },
            { id: 2, grp: "a" },
            { id: 3, grp: "b" },
        }
    }

    test preserves_distinct_row_multiplicity() using d {
        assert_eq(distinct_then_map(), [{ grp: "a" }, { grp: "a" }, { grp: "b" }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn bug_pg_sort_then_distinct_loses_first_occurrence_order() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, grp TEXT NOT NULL);";
    let src = r#"
import schema::items;

query sorted_distinct() {
    items.sort(:id desc).map(\r -> { grp: r.grp }).distinct()
}

suite s {
    db d {
        items {
            { id: 1, grp: "a" },
            { id: 2, grp: "b" },
            { id: 3, grp: "a" },
            { id: 4, grp: "c" },
            { id: 5, grp: "b" },
        }
    }

    test preserves_first_occurrence() using d {
        assert_eq(sorted_distinct(), [{ grp: "b" }, { grp: "c" }, { grp: "a" }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

// ============================================================================
// filter_join / exclude_join, set ops, group_by, joins
// ============================================================================

#[test]
fn parity_filter_join_and_exclude_join_nullable_and_mods() {
    let ddl = r#"
CREATE TABLE left_t (id BIGINT PRIMARY KEY, k BIGINT, tag TEXT NOT NULL);
CREATE TABLE right_t (id BIGINT PRIMARY KEY, k BIGINT, active BOOLEAN);
"#;
    let src = r#"
import schema::left_t;
import schema::right_t;

query semi() {
    left_t.filter_join(right_t, \(l, r) -> l.k == r.k).sort(:id asc).map(\l -> { id: l.id })
}

query anti() {
    left_t.exclude_join(right_t, \(l, r) -> l.k == r.k).sort(:id asc).map(\l -> { id: l.id })
}

query semi_empty_right() {
    left_t.filter_join(right_t.filter(\_ -> false), \(l, r) -> l.k == r.k).map(\l -> { id: l.id })
}

query anti_empty_right() {
    left_t.exclude_join(right_t.filter(\_ -> false), \(l, r) -> l.k == r.k).sort(:id asc).map(\l -> { id: l.id })
}

query self_semi_cte() {
    let base = left_t.filter(\l -> !is_unknown(l.k));
    base.filter_join(base, \(a, b) -> a.k == b.k && a.id != b.id).sort(:id asc).map(\l -> { id: l.id })
}

query semi_with_unknown_pred() {
    left_t.filter_join(right_t, \(l, r) -> l.k == r.k && r.active).sort(:id asc).map(\l -> { id: l.id })
}

query anti_with_unknown_pred() {
    left_t.exclude_join(right_t, \(l, r) -> l.k == r.k && r.active).sort(:id asc).map(\l -> { id: l.id })
}

modify update_via_semi(new_tag: text, allowed: List<int>) {
    left_t
        .filter_join(right_t.filter(\r -> r.id in allowed), \(l, r) -> l.k == r.k)
        .update(\l -> l { tag: new_tag })
}

modify delete_via_self_anti() {
    left_t
        .exclude_join(left_t, \(a, b) -> a.k == b.k && a.id != b.id)
        .delete()
}

query all_left() {
    left_t.sort(:id asc).map(\l -> { id: l.id, tag: l.tag })
}

suite s {
    db d {
        left_t {
            { id: 1, k: 10,      tag: "orig" },
            { id: 2, k: 10,      tag: "orig" },
            { id: 3, k: 20,      tag: "orig" },
            { id: 4, k: 30,      tag: "orig" },
            { id: 5, k: unknown, tag: "orig" },
        }
        right_t {
            { id: 100, k: 10,      active: true },
            { id: 101, k: 10,      active: false },
            { id: 102, k: 20,      active: unknown },
            { id: 103, k: unknown, active: true },
        }
    }

    test semi_anti_complements_and_mods() using d {
        assert_eq(semi(), [{ id: 1 }, { id: 2 }, { id: 3 }]);
        assert_eq(anti(), [{ id: 4 }, { id: 5 }]);
        assert_eq(semi_empty_right(), []);
        assert_eq(len(anti_empty_right()), 5);
        assert_eq(self_semi_cte(), [{ id: 1 }, { id: 2 }]);
        assert_eq(semi_with_unknown_pred(), [{ id: 1 }, { id: 2 }]);
        assert_eq(anti_with_unknown_pred(), [{ id: 3 }, { id: 4 }, { id: 5 }]);

        assert_eq(update_via_semi("hit", [102]), 1);
        assert_eq(all_left(), [
            { id: 1, tag: "orig" },
            { id: 2, tag: "orig" },
            { id: 3, tag: "hit" },
            { id: 4, tag: "orig" },
            { id: 5, tag: "orig" },
        ]);

        assert_eq(delete_via_self_anti(), 3);
        assert_eq(all_left(), [
            { id: 1, tag: "orig" },
            { id: 2, tag: "orig" },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_set_ops_group_by_and_joins_with_unknown() {
    let ddl = r#"
CREATE TABLE a (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT);
CREATE TABLE b (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT);
"#;
    let src = r#"
import schema::a;
import schema::b;

query set_union() {
    a.map(\r -> { k: r.k }).union(b.map(\r -> { k: r.k })).sort(:k asc unknowns_first)
}
query set_union_all() {
    a.map(\r -> { k: r.k }).union_all(b.map(\r -> { k: r.k })).sort(:k asc unknowns_first)
}
query set_intersect() {
    a.map(\r -> { k: r.k }).intersect(b.map(\r -> { k: r.k })).sort(:k asc unknowns_first)
}
query set_except() {
    a.map(\r -> { k: r.k }).except(b.map(\r -> { k: r.k })).sort(:k asc unknowns_first)
}
query grp() {
    a.group_by(:k, \r -> {
        k: r.k,
        cnt: count(),
        cnt_v: count(r.v),
        cnt_d: count_distinct(r.v),
        mn: min(r.v),
        mx: max(r.v),
    }).sort(:k asc unknowns_first)
}
query agg_empty() {
    a.filter(\_ -> false).aggregate(\r -> { cnt: count(), s: sum(r.v), av: avg(r.v), mn: min(r.v) })
}
query ljoin() {
    a.left_join(b, \(x, y) -> x.k == y.k, \(x, y) -> { aid: x.id, bid: y.id })
        .sort(:aid asc, :bid asc unknowns_last)
}
query rjoin() {
    a.right_join(b, \(x, y) -> x.k == y.k, \(x, y) -> { aid: x.id, bid: y.id })
        .sort(:bid asc, :aid asc unknowns_last)
}

suite s {
    db d {
        a {
            { id: 1, k: 1,       v: 10 },
            { id: 2, k: 1,       v: 10 },
            { id: 3, k: 2,       v: unknown },
            { id: 4, k: unknown, v: 5 },
        }
        b {
            { id: 10, k: 1,       v: 1 },
            { id: 11, k: 3,       v: 2 },
            { id: 12, k: unknown, v: 3 },
        }
    }

    test set_group_join_parity() using d {
        assert_eq(set_union(), [{ k: unknown }, { k: 1 }, { k: 2 }, { k: 3 }]);
        assert_eq(len(set_union_all()), 7);
        assert_eq(set_intersect(), [{ k: unknown }, { k: 1 }]);
        assert_eq(set_except(), [{ k: 2 }]);
        assert_eq(grp(), [
            { k: unknown, cnt: 1, cnt_v: 1, cnt_d: 1, mn: 5,       mx: 5 },
            { k: 1,       cnt: 2, cnt_v: 2, cnt_d: 1, mn: 10,      mx: 10 },
            { k: 2,       cnt: 1, cnt_v: 0, cnt_d: 0, mn: unknown, mx: unknown },
        ]);
        assert_eq(agg_empty(), [{ cnt: 0, s: unknown, av: unknown, mn: unknown }]);
        assert_eq(ljoin(), [
            { aid: 1, bid: 10 },
            { aid: 2, bid: 10 },
            { aid: 3, bid: unknown },
            { aid: 4, bid: unknown },
        ]);
        assert_eq(rjoin(), [
            { aid: 1,       bid: 10 },
            { aid: 2,       bid: 10 },
            { aid: unknown, bid: 11 },
            { aid: unknown, bid: 12 },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn bug_pg_sum_bigint_returns_numeric_breaks_int_params_and_div() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, v BIGINT NOT NULL);";
    let src = r#"
import schema::t;

query sum_plus_param(bonus: int) {
    t.group_by(:k, \r -> { k: r.k, s: sum(r.v) ?? 0 })
        .map(\g -> { k: g.k, s: g.s + bonus })
}

query sum_gt_param(min_s: int) {
    t.group_by(:k, \r -> { k: r.k, s: sum(r.v) ?? 0 })
        .filter(\g -> g.s > min_s)
        .map(\g -> { k: g.k })
}

query sum_div_two() {
    t.group_by(:k, \r -> { k: r.k, s: sum(r.v) ?? 0 })
        .map(\g -> { k: g.k, half: g.s / 2 })
}

suite s {
    db d { t { { id: 1, k: 1, v: 2 }, { id: 2, k: 1, v: 3 } } }
    test sum_plus() using d { assert_eq(sum_plus_param(10), [{ k: 1, s: 15 }]); }
    test sum_gt() using d { assert_eq(sum_gt_param(4), [{ k: 1 }]); }
    test sum_div() using d { assert_eq(sum_div_two(), [{ k: 1, half: 2 }]); }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

#[test]
fn bug_pg_avg_bigint_returns_numeric_breaks_float8_param() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT NOT NULL, v BIGINT NOT NULL);";
    let src = r#"
import schema::t;

query avg_plus_param(delta: float8) {
    t.group_by(:k, \r -> { k: r.k, a: avg(r.v) ?? 0.0 })
        .map(\g -> { k: g.k, a: g.a + delta })
}

suite s {
    db d { t { { id: 1, k: 1, v: 2 }, { id: 2, k: 1, v: 3 } } }
    test avg_plus() using d { assert_eq(avg_plus_param(0.5), [{ k: 1, a: 3.0 }]); }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

// ============================================================================
// update_from_join, on_conflict, bulk insert, returning
// ============================================================================

#[test]
fn parity_update_from_join_bulk_insert_and_on_conflict() {
    let ddl = r#"
CREATE TABLE accounts (id BIGINT PRIMARY KEY, k BIGINT, bal BIGINT NOT NULL, note VARCHAR(255) DEFAULT 'def');
CREATE TABLE deltas (id BIGINT PRIMARY KEY, k BIGINT, amt BIGINT NOT NULL);
"#;
    let src = r#"
import schema::accounts;
import schema::deltas;

struct NewAcct {
    id: int,
    k: Maybe<int>,
    bal: int,
    note: Maybe<text>,
}

modify apply_agg_deltas(min_id: int) {
    let totals = deltas
        .filter(\d -> !is_unknown(d.k))
        .group_by(:k, \d -> { k: d.k, total: sum(d.amt) ?? 0 });
    accounts
        .filter(\a -> a.id >= min_id)
        .update_from_join(totals, \(a, t) -> a.k == t.k, \(a, t) -> a { bal: a.bal + t.total })
}

modify apply_self_join() {
    accounts.update_from_join(
        accounts,
        \(child, parent) -> child.k == parent.id && child.id != parent.id,
        \(child, parent) -> child { bal: child.bal + parent.bal },
    )
}

modify noop_update_from_join() {
    let mut_fn = \(a, _d) -> a;
    accounts.update_from_join(deltas, \(a, d) -> a.k == d.k, mut_fn)
}

modify bulk_insert(rows: List<NewAcct>) {
    accounts.insert(rows)
}

modify bulk_insert_ignore(rows: List<NewAcct>) {
    accounts.insert(rows).on_conflict()
}

modify insert_rel_ignore() {
    let src = deltas
        .filter(\d -> d.id == 1)
        .map(\d -> { id: d.id, k: d.k, bal: d.amt });
    accounts.insert(src).on_conflict()
}

query list_accounts() {
    accounts.sort(:id asc).map(\a -> { id: a.id, k: a.k, bal: a.bal, note: a.note })
}

suite s {
    db d {
        accounts {
            { id: 1, k: 10,      bal: 100 },
            { id: 2, k: 10,      bal: 200 },
            { id: 3, k: unknown, bal: 300 },
            { id: 4, k: 1,       bal: 50 },
        }
        deltas {
            { id: 1, k: 10,      amt: 5 },
            { id: 2, k: 10,      amt: 7 },
            { id: 3, k: unknown, amt: 999 },
        }
    }

    test agg_update_and_bulk() using d {
        assert_eq(noop_update_from_join(), 0);
        assert_eq(apply_agg_deltas(2), 1);
        assert_eq(list_accounts(), [
            { id: 1, k: 10,      bal: 100, note: "def" },
            { id: 2, k: 10,      bal: 212, note: "def" },
            { id: 3, k: unknown, bal: 300, note: "def" },
            { id: 4, k: 1,       bal: 50,  note: "def" },
        ]);

        assert_eq(apply_self_join(), 1);
        assert_eq(list_accounts(), [
            { id: 1, k: 10,      bal: 100, note: "def" },
            { id: 2, k: 10,      bal: 212, note: "def" },
            { id: 3, k: unknown, bal: 300, note: "def" },
            { id: 4, k: 1,       bal: 150, note: "def" },
        ]);

        let empty: List<NewAcct> = [];
        assert_eq(bulk_insert(empty), 0);
        assert_eq(bulk_insert([
            NewAcct { id: 5, k: unknown, bal: 1, note: unknown },
            NewAcct { id: 6, k: 99,      bal: 2, note: "ok" },
        ]), 2);
        assert_eq(bulk_insert_ignore([
            NewAcct { id: 1, k: 0, bal: 999, note: "dup" },
            NewAcct { id: 7, k: 0, bal: 3,   note: "new" },
        ]), 1);
        assert_eq(insert_rel_ignore(), 0);
        assert_eq(list_accounts(), [
            { id: 1, k: 10,      bal: 100, note: "def" },
            { id: 2, k: 10,      bal: 212, note: "def" },
            { id: 3, k: unknown, bal: 300, note: "def" },
            { id: 4, k: 1,       bal: 150, note: "def" },
            { id: 5, k: unknown, bal: 1,   note: unknown },
            { id: 6, k: 99,      bal: 2,   note: "ok" },
            { id: 7, k: 0,       bal: 3,   note: "new" },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_returning_and_targeted_upsert_sqlite_pg() {
    let ddl = r#"
CREATE TABLE kv (
    id BIGINT PRIMARY KEY,
    val BIGINT NOT NULL,
    doubled BIGINT GENERATED ALWAYS AS (val * 2) STORED,
    tag TEXT NOT NULL DEFAULT 'init'
);
CREATE TABLE src (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);
"#;
    let src = r#"
import schema::kv;
import schema::src;

struct KvRow { id: int, val: int }
type KvRec = { id: int, val: int, doubled: Maybe<int>, tag: text };

modify upsert_one(id: int, val: int) {
    kv.insert({ id: id, val: val })
        .on_conflict(:id, \(e, x) -> e { val: e.val + x.val, tag: "upserted" })
        .returning(\r -> { id: r.id, val: r.val, doubled: r.doubled, tag: r.tag })
}

modify upsert_nothing(id: int, val: int) {
    kv.insert({ id: id, val: val })
        .on_conflict(:id)
        .returning(\r -> { id: r.id })
}

modify upsert_dyn_empty(id: int, val: int, do_upd: bool) {
    var upd: \(KvRec, KvRec) -> KvRec = \(e, _x) -> e;
    if do_upd {
        upd = \(e, x) -> e { val: x.val };
    }
    kv.insert({ id: id, val: val })
        .on_conflict(:id, upd)
        .returning(\r -> { id: r.id, val: r.val })
}

modify bulk_ret(rows: List<KvRow>) {
    kv.insert(rows).returning(\r -> { id: r.id, doubled: r.doubled })
}

modify upd_join_ret() {
    kv.update_from_join(src, \(k, s) -> k.id == s.id, \(k, s) -> k { val: s.val })
        .returning(\r -> { id: r.id, val: r.val, doubled: r.doubled })
}

modify del_ret(id: int) {
    kv.filter(\r -> r.id == id).delete().returning(\r -> { id: r.id, val: r.val })
}

suite s {
    db d {
        kv { { id: 1, val: 10 } }
        src { { id: 1, val: 25 } }
    }

    test returning_lifecycle() using d {
        assert_eq(upsert_one(2, 5), [{ id: 2, val: 5, doubled: 10, tag: "init" }]);
        assert_eq(upsert_one(1, 3), [{ id: 1, val: 13, doubled: 26, tag: "upserted" }]);
        assert_eq(upsert_nothing(1, 99), []);
        assert_eq(upsert_dyn_empty(1, 99, false), []);
        assert_eq(upsert_dyn_empty(3, 7, false), [{ id: 3, val: 7 }]);
        let empty: List<KvRow> = [];
        assert_eq(bulk_ret(empty), []);
        assert_bag_eq(bulk_ret([KvRow { id: 4, val: 2 }, KvRow { id: 5, val: 3 }]), [
            { id: 4, doubled: 4 },
            { id: 5, doubled: 6 },
        ]);
        assert_eq(upd_join_ret(), [{ id: 1, val: 25, doubled: 50 }]);
        assert_eq(del_ret(2), [{ id: 2, val: 5 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src);
    for b in [Backend::Mysql, Backend::Mariadb] {
        assert!(run_compile_only(
            b,
            ddl,
            "import schema::kv; modify m() { kv.insert({ id: 1, val: 1 }).returning(\\r -> { id: r.id }) }"
        )
        .is_err());
    }
}

#[test]
fn parity_simultaneous_swap_sqlite_pg_and_update_from_join() {
    let ddl = "CREATE TABLE pair (id BIGINT PRIMARY KEY, a BIGINT NOT NULL, b BIGINT NOT NULL); CREATE TABLE keys_t (id BIGINT PRIMARY KEY);";
    let src_ufj = r#"
import schema::pair;
import schema::keys_t;
modify swap_ufj() {
    pair.update_from_join(keys_t, \(p, k) -> p.id == k.id, \(p, _k) -> p { a: p.b, b: p.a })
}
query get() { pair.filter(\r -> r.id == 1).map(\r -> { a: r.a, b: r.b }).one() }
suite s {
    db d { pair { { id: 1, a: 10, b: 20 } } keys_t { { id: 1 } } }
    test update_from_join_swap() using d { let _ = swap_ufj(); assert_eq(get(), { a: 20, b: 10 }); }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src_ufj);

    let src_upd = r#"
import schema::pair;
modify swap_upd() { pair.filter(\r -> r.id == 1).update(\r -> r { a: r.b, b: r.a }) }
modify swap_upsert() { pair.insert({ id: 1, a: 99, b: 88 }).on_conflict(:id, \(e, _x) -> e { a: e.b, b: e.a }) }
query get() { pair.filter(\r -> r.id == 1).map(\r -> { a: r.a, b: r.b }).one() }
suite s {
    db d { pair { { id: 1, a: 10, b: 20 } } }
    test update_swap() using d { assert_eq(swap_upd(), 1); assert_eq(get(), { a: 20, b: 10 }); }
    test on_conflict_swap() using d { assert_eq(swap_upsert(), 1); assert_eq(get(), { a: 20, b: 10 }); }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src_upd);
}

#[test]
fn bug_mariadb_simultaneous_column_swap_update_and_upsert() {
    let ddl = "CREATE TABLE pair (id BIGINT PRIMARY KEY, a BIGINT NOT NULL, b BIGINT NOT NULL);";
    let src = r#"
import schema::pair;

modify swap_upd() {
    pair.filter(\r -> r.id == 1).update(\r -> r { a: r.b, b: r.a })
}
modify swap_upsert() {
    pair.insert({ id: 1, a: 99, b: 88 }).on_conflict(\(e, _x) -> e { a: e.b, b: e.a })
}
query get() {
    pair.filter(\r -> r.id == 1).map(\r -> { a: r.a, b: r.b }).one()
}

suite s {
    db d { pair { { id: 1, a: 10, b: 20 } } }
    test update_swap() using d { let _ = swap_upd(); assert_eq(get(), { a: 20, b: 10 }); }
    test on_conflict_swap() using d { let _ = swap_upsert(); assert_eq(get(), { a: 20, b: 10 }); }
}
"#;
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn mysql_and_mariadb_on_conflict_does_not_swallow_fk_violation() {
    let ddl = r#"
CREATE TABLE parent (id BIGINT PRIMARY KEY);
CREATE TABLE child (id BIGINT PRIMARY KEY, pid BIGINT NOT NULL, val BIGINT NOT NULL, FOREIGN KEY (pid) REFERENCES parent(id));
"#;
    let src = r#"
import schema::parent;
import schema::child;

modify ignore_fk() {
    child.insert({ id: 9, pid: 999, val: 1 }).on_conflict()
}

suite s {
    db d { parent { { id: 1 } } }
    test on_conflict_does_not_swallow_fk_violation() using d {
        assert_err(ignore_fk());
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src);
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
}

// MySQL/MariaDB preserve native affected_rows semantics (2 for an updated duplicate row).
#[test]
fn mysql_and_mariadb_on_conflict_do_update_affected_rows_returns_two() {
    let ddl = "CREATE TABLE kv (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);";
    let src = r#"
import schema::kv;

modify upsert(id: int, val: int) {
    kv.insert({ id: id, val: val }).on_conflict(\(e, x) -> e { val: x.val })
}

suite s {
    db d { kv { { id: 1, val: 10 } } }
    test affected_row_count() using d {
        assert_eq(upsert(1, 20), 2);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
}

// Without CLIENT_FOUND_ROWS, MySQL/MariaDB return 0 for an UPDATE matching an unchanged row,
// while SQLite and PostgreSQL return 1.
#[test]
fn update_unchanged_row_affected_rows_matches_native_driver() {
    let ddl = "CREATE TABLE kv (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);";
    let src_matched = r#"
import schema::kv;

modify set_same() {
    kv.filter(\r -> r.id == 1).update(\r -> r { val: 10 })
}

suite s {
    db d { kv { { id: 1, val: 10 } } }
    test affected_row_count() using d {
        assert_eq(set_same(), 1);
    }
}
"#;
    let src_changed = src_matched.replace("assert_eq(set_same(), 1);", "assert_eq(set_same(), 0);");
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src_matched);
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, &src_changed);
}

// ============================================================================
// window functions & frame ranges (..=)
// ============================================================================

#[test]
fn parity_window_functions_and_frames() {
    let ddl = "CREATE TABLE scores (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, x BIGINT, v BIGINT);";
    let src = r#"
import schema::scores;

query win_agg_frames() {
    scores
        .window(partition(:grp), sort(:id asc), rows(..=@), \r -> r { run_sum: sum(r.v), run_cnt: count() })
        .window(partition(:grp), sort(:id asc), rows(..=@-1), \r -> r { prev_sum: sum(r.v) })
        .window(partition(:grp), sort(:id asc), rows(@-1..=@+1), \r -> r { slide_sum: sum(r.v) })
        .window(partition(:grp), sort(:id asc), rows(@..=), \r -> r { rem_sum: sum(r.v) })
        .sort(:id asc)
        .map(\r -> {
            id: r.id,
            run_sum: r.run_sum,
            run_cnt: r.run_cnt,
            prev_sum: r.prev_sum,
            slide_sum: r.slide_sum,
            rem_sum: r.rem_sum,
        })
}

query win_ranking_and_nav() {
    scores
        .filter(\r -> r.grp == "a")
        .window(sort(:x asc unknowns_last), \r -> r {
            rn_rank: rank(),
            dr: dense_rank(),
        })
        .window(sort(:id asc), \r -> {
            id: r.id,
            rn: row_number(),
            prev_v: lag(r.v, 1),
            next_v: lead(r.v, 1),
            rn_rank: r.rn_rank,
            dr: r.dr,
            fv: first_value(r.v),
            lv: last_value(r.v),
            nv: nth_value(r.v, 2),
            half: avg(r.v),
        })
        .sort(:id asc)
}

query win_range_no_offset() {
    scores
        .filter(\r -> r.grp == "a")
        .window(sort(:x asc unknowns_last), range(..=@), \r -> {
            id: r.id,
            rsum: sum(r.v),
        })
        .sort(:id asc)
}

query win_range_offset_non_null() {
    scores
        .filter(\r -> !is_unknown(r.x))
        .window(sort(:x asc), range(@-5..=@+5), \r -> {
            id: r.id,
            win_sum: sum(r.v),
        })
        .sort(:id asc)
}

suite s {
    db d {
        scores {
            { id: 1, grp: "a", x: 10,      v: 1 },
            { id: 2, grp: "a", x: 10,      v: 2 },
            { id: 3, grp: "a", x: 20,      v: 3 },
            { id: 4, grp: "a", x: unknown, v: 4 },
            { id: 5, grp: "b", x: 15,      v: 10 },
        }
    }

    test window_parity() using d {
        assert_eq(win_agg_frames(), [
            { id: 1, run_sum: 1,  run_cnt: 1, prev_sum: unknown, slide_sum: 3,  rem_sum: 10 },
            { id: 2, run_sum: 3,  run_cnt: 2, prev_sum: 1,       slide_sum: 6,  rem_sum: 9 },
            { id: 3, run_sum: 6,  run_cnt: 3, prev_sum: 3,       slide_sum: 9,  rem_sum: 7 },
            { id: 4, run_sum: 10, run_cnt: 4, prev_sum: 6,       slide_sum: 7,  rem_sum: 4 },
            { id: 5, run_sum: 10, run_cnt: 1, prev_sum: unknown, slide_sum: 10, rem_sum: 10 },
        ]);
        assert_eq(win_ranking_and_nav(), [
            { id: 1, rn: 1, prev_v: unknown, next_v: 2,       rn_rank: 1, dr: 1, fv: 1, lv: 1, nv: unknown, half: 1.0 },
            { id: 2, rn: 2, prev_v: 1,       next_v: 3,       rn_rank: 1, dr: 1, fv: 1, lv: 2, nv: 2,       half: 1.5 },
            { id: 3, rn: 3, prev_v: 2,       next_v: 4,       rn_rank: 3, dr: 2, fv: 1, lv: 3, nv: 2,       half: 2.0 },
            { id: 4, rn: 4, prev_v: 3,       next_v: unknown, rn_rank: 4, dr: 3, fv: 1, lv: 4, nv: 2,       half: 2.5 },
        ]);
        assert_eq(win_range_no_offset(), [
            { id: 1, rsum: 3 },
            { id: 2, rsum: 3 },
            { id: 3, rsum: 6 },
            { id: 4, rsum: 10 },
        ]);
        assert_eq(win_range_offset_non_null(), [
            { id: 1, win_sum: 13 },
            { id: 2, win_sum: 13 },
            { id: 3, win_sum: 13 },
            { id: 5, win_sum: 16 },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_window_lag_lead_default_sqlite_and_pg() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT);";
    let src = r#"
import schema::t;

query q() {
    t.window(sort(:id asc), \r -> {
        id: r.id,
        p: lag(r.v, 1, -1),
        n: lead(r.v, 1, 99),
        pr: percent_rank(),
        cd: cume_dist(),
        nt: ntile(2),
    }).sort(:id asc)
}

suite s {
    db d { t { { id: 1, v: 10 }, { id: 2, v: unknown }, { id: 3, v: 30 } } }
    test lag_lead_default() using d {
        assert_eq(q(), [
            { id: 1, p: -1,      n: unknown, pr: 0.0, cd: 1.0 / 3.0, nt: 1 },
            { id: 2, p: 10,      n: 30,      pr: 0.5, cd: 2.0 / 3.0, nt: 1 },
            { id: 3, p: unknown, n: 99,      pr: 1.0, cd: 1.0,       nt: 2 },
        ]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src);
}

#[test]
fn bug_mariadb_window_lag_lead_three_arg_default_syntax_error() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.window(sort(:id asc), \r -> { id: r.id, p: lag(r.v, 1, -1), n: lead(r.v, 1, 99) }).sort(:id asc) }
suite s {
    db d { t { { id: 1, v: 10 }, { id: 2, v: 20 } } }
    test three_arg_lag_lead() using d {
        assert_eq(q(), [{ id: 1, p: -1, n: 20 }, { id: 2, p: 10, n: 99 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Mariadb], ddl, src);
}

#[test]
fn bug_mariadb_window_range_offset_drops_null_ordering() {
    let ddl = "CREATE TABLE scores (id BIGINT PRIMARY KEY, x BIGINT, v BIGINT NOT NULL);";
    let src = r#"
import schema::scores;

query win_range_nulls() {
    scores
        .window(sort(:x asc unknowns_last), range(..=@+5), \r -> {
            id: r.id,
            s: sum(r.v),
        })
        .sort(:id asc)
}

suite s {
    db d {
        scores {
            { id: 1, x: 10,      v: 1 },
            { id: 2, x: 20,      v: 2 },
            { id: 3, x: unknown, v: 100 },
        }
    }

    test range_offset_respects_unknowns_last() using d {
        assert_eq(win_range_nulls(), [
            { id: 1, s: 1 },
            { id: 2, s: 3 },
            { id: 3, s: 103 },
        ]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src);
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
}

// ============================================================================
// cast vs SQL CAST parity, can_cast vs eval_cast, arithmetic parity
// ============================================================================

#[test]
fn parity_basic_cast_script_and_sql() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, i BIGINT, f DOUBLE PRECISION, s TEXT, b BOOLEAN);";
    let src = r#"
import schema::t;

query q_cast() {
    t.sort(:id asc).map(\r -> {
        id: r.id,
        i_to_t: cast(r.i, text),
        i_to_f: cast(r.i, __FLOAT__),
        t_to_i: cast(r.s, int),
        t_to_f: cast(r.s, __FLOAT__),
    })
}

suite s {
    db d {
        t {
            { id: 1, i: 42,      f: 3.5,     s: "42",    b: true },
            { id: 2, i: -7,      f: -2.0,    s: " -7 ",  b: false },
            { id: 3, i: unknown, f: unknown, s: unknown, b: unknown },
        }
    }

    test valid_casts_match_eval_cast() using d {
        assert_eq(q_cast(), [
            { id: 1, i_to_t: cast(42, text),  i_to_f: cast(42, __FLOAT__),  t_to_i: cast("42", int),   t_to_f: cast("42", __FLOAT__) },
            { id: 2, i_to_t: cast(-7, text),  i_to_f: cast(-7, __FLOAT__),  t_to_i: cast(" -7 ", int), t_to_f: cast(" -7 ", __FLOAT__) },
            { id: 3, i_to_t: unknown,         i_to_f: unknown,              t_to_i: unknown,           t_to_f: unknown },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_int_overflow_errors_across_backends() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.map(\r -> { id: r.id, y: r.x + 1 }) }
suite s {
    db d { t { { id: 1, x: 9223372036854775807 } } }
    test overflow_errors() using d { assert_err(q()); }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn bug_sqlite_can_cast_allows_pairs_rejected_by_eval_cast() {
    let samples: [(&str, SqliteScalar); 5] = [
        ("bool", SqliteScalar::Bool(true)),
        ("int", SqliteScalar::Int(1)),
        ("real", SqliteScalar::Real(1.5)),
        ("text", SqliteScalar::Text("1".to_string())),
        ("blob", SqliteScalar::Blob(b"1".to_vec())),
    ];
    let mut mismatches = Vec::new();
    for (from_name, val) in &samples {
        for (to_name, _) in &samples {
            let from = ScalarType::new(*from_name);
            let to = ScalarType::new(*to_name);
            let allowed = SqliteDialect.can_cast(&from, &to);
            let ok = SqliteRuntime.eval_cast(val, &to).is_ok();
            if allowed != ok {
                mismatches.push(format!("{from_name}->{to_name}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "mismatches: {mismatches:?}");
}

#[test]
fn bug_pg_and_mariadb_cast_float_to_int_rounds_unlike_eval_cast() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, f DOUBLE PRECISION NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, sql_i: cast(r.f, int) }) }
suite s {
    db d { t { { id: 1, f: 1.9 }, { id: 2, f: -1.9 } } }
    test matches_eval_cast() using d {
        assert_eq(q(), [{ id: 1, sql_i: cast(1.9, int) }, { id: 2, sql_i: cast(-1.9, int) }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite], ddl, src);
    assert_suite_passes_on(&[Backend::Postgres, Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn bug_mariadb_cast_text_to_bool_sql_vs_eval_cast() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, b: cast(r.s, bool) }) }
suite s {
    db d { t { { id: 1, s: "true" }, { id: 2, s: "false" }, { id: 3, s: "1" }, { id: 4, s: "0" } } }
    test text_to_bool_matches_eval_cast() using d {
        assert_eq(q(), [
            { id: 1, b: cast("true", bool) },
            { id: 2, b: cast("false", bool) },
            { id: 3, b: cast("1", bool) },
            { id: 4, b: cast("0", bool) },
        ]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn bug_sqlite_cast_real_to_text_sql_vs_eval_cast() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, f DOUBLE PRECISION NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, s: cast(r.f, text) }) }
suite s {
    db d { t { { id: 1, f: 1.0 } } }
    test matches_eval_cast() using d {
        assert_eq(q(), [{ id: 1, s: cast(1.0, text) }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres, Backend::Mariadb, Backend::Mysql], ddl, src);
    assert_suite_passes_on(&[Backend::Sqlite], ddl, src);
}

#[test]
fn bug_pg_cast_bytea_to_text_sql_vs_eval_cast() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, b BYTEA NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, s: cast(r.b, text) }) }
suite s {
    db d { t { { id: 1, b: cast("hi", bytea) } } }
    test matches_eval_cast() using d {
        let raw = cast("hi", bytea);
        assert_eq(q(), [{ id: 1, s: cast(raw, text) }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

// Query-phase cast lowers directly to the host engine's SQL CAST (error on PostgreSQL,
// 0 on SQLite/MariaDB/MySQL), while script-phase eval_cast remains strict everywhere.
#[test]
fn cast_invalid_text_to_int_follows_host_sql_and_strict_eval() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT NOT NULL);";
    let src_err = r#"
import schema::t;
query q() { t.map(\r -> { id: r.id, n: cast(r.s, int) }) }
suite s {
    db d { t { { id: 1, s: "abc" } } }
    test rejects_invalid_text() using d {
        assert_err(cast("abc", int));
        assert_err(q());
    }
}
"#;
    let src_zero = src_err.replace(
        "assert_err(q());",
        "assert_eq(q(), [{ id: 1, n: 0 }]);",
    );
    assert_suite_passes_on(&[Backend::Postgres], ddl, src_err);
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Mariadb, Backend::Mysql], ddl, &src_zero);
}

#[test]
fn bug_pg_eval_cast_text_to_bool_rejects_pg_synonyms() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, b: cast(r.s, bool) }) }
suite s {
    db d { t { { id: 1, s: "yes" }, { id: 2, s: "TRUE" } } }
    test eval_cast_accepts_pg_bool_synonyms() using d {
        assert_eq(q(), [{ id: 1, b: true }, { id: 2, b: true }]);
        assert_eq(cast("yes", bool), true);
        assert_eq(cast("TRUE", bool), true);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

#[test]
fn bug_sqlite_and_pg_float_modulo_sql_vs_eval_binop() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, a DOUBLE PRECISION NOT NULL, b DOUBLE PRECISION NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, m: r.a % r.b }) }
suite s {
    db d { t { { id: 1, a: 5.5, b: 2.0 } } }
    test float_mod_matches_eval() using d {
        assert_eq(q(), [{ id: 1, m: 5.5 % 2.0 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, src);
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, src);
}

#[test]
fn bug_sqlite_and_mysql_decode_null_into_non_nullable_on_div_zero() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.map(\r -> { id: r.id, y: r.x / 0 }) }
suite s {
    db d { t { { id: 1, x: 10 } } }
    test div_by_zero_errors_not_null() using d {
        assert_err(10 / 0);
        assert_err(q());
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn bug_sqlite_and_mysql_eval_cast_non_finite_float_to_int_saturates() {
    let int_ty = ScalarType::int();
    assert!(SqliteRuntime.eval_cast(&SqliteScalar::Real(f64::NAN), &int_ty).is_err());
    assert!(SqliteRuntime.eval_cast(&SqliteScalar::Real(f64::INFINITY), &int_ty).is_err());
    assert!(MysqlRuntime.eval_cast(&MysqlScalar::Float8(f64::NAN), &int_ty).is_err());
    assert!(MysqlRuntime.eval_cast(&MysqlScalar::Float8(f64::INFINITY), &int_ty).is_err());
}

// ============================================================================
// Composite-return QueryValue execution & recursive materialization in suites
// ============================================================================

#[test]
fn parity_composite_query_value_and_suite_materialization() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL, pos BIGINT NOT NULL);";
    let src = r#"
import schema::items;

type Row = { id: int, name: text };

struct Inner {
    pick: First<Row>,
    count_hint: int,
}

enum Choice {
    Empty,
    Pair(rel Row, int),
    Named { exact: One<Row>, list: rel Row },
}

struct Dashboard {
    top: rel Row,
    reused: rel Row,
    inner: Inner,
    opt_inner: Maybe<Inner>,
    pair: (int, First<Row>),
    choice: Choice,
    many_lists: List<rel Row>,
}

query build_dashboard(mode: int) -> Dashboard {
    let ordered = items.sort(:pos asc, :id asc).map(\i -> { id: i.id, name: i.name });
    let ch = match mode {
        0 => Choice::Empty,
        1 => Choice::Pair(ordered.limit(1), 7),
        _ => Choice::Named { list: ordered.limit(1), exact: ordered.filter(\r -> r.id == 2).one() },
    };
    let opt = if mode == 0 {
        unknown
    } else {
        Inner { pick: ordered.filter(\r -> r.id == 3).first(), count_hint: 1 }
    };
    Dashboard {
        top: ordered.limit(2),
        reused: ordered.offset(2),
        inner: Inner { pick: ordered.first(), count_hint: 2 },
        opt_inner: opt,
        pair: (mode, ordered.filter(\r -> r.id == 999).first()),
        choice: ch,
        many_lists: [ordered.limit(1), ordered.filter(\r -> r.id == 3)],
    }
}

query pure_scalar(x: int) -> int { x + 1 }
query pure_unit() -> () {}
query get_one(id: int) -> One<Row> {
    items.filter(\i -> i.id == id).map(\i -> { id: i.id, name: i.name }).one()
}
query get_one_all() -> One<Row> {
    items.map(\i -> { id: i.id, name: i.name }).one()
}

suite s {
    db base {
        items {
            { id: 1, name: "alpha", pos: 10 },
            { id: 2, name: "beta",  pos: 20 },
        }
    }

    db extended from base {
        items {
            { id: 3, name: "gamma", pos: 30 },
        }
    }

    test composite_materialization(mode: int) using extended {
        assert_eq(pure_scalar(4), 5);
        assert_eq(pure_unit(), ());
        let d = build_dashboard(mode);
        assert_eq(d.top, [{ id: 1, name: "alpha" }, { id: 2, name: "beta" }]);
        assert_eq(d.reused, [{ id: 3, name: "gamma" }]);
        assert_eq(d.inner, Inner { pick: { id: 1, name: "alpha" }, count_hint: 2 });
        assert_eq(d.pair, (mode, unknown));
        assert_eq(d.many_lists, [[{ id: 1, name: "alpha" }], [{ id: 3, name: "gamma" }]]);
        match mode {
            0 => {
                assert_eq(d.opt_inner, unknown);
                match d.choice {
                    Choice::Empty => {},
                    _ => assert(false, "expected Empty"),
                }
            }
            1 => {
                assert_eq(d.opt_inner, Inner { pick: { id: 3, name: "gamma" }, count_hint: 1 });
                match d.choice {
                    Choice::Pair(rows, n) => {
                        assert_eq(rows, [{ id: 1, name: "alpha" }]);
                        assert_eq(n, 7);
                    }
                    _ => assert(false, "expected Pair"),
                }
            }
            _ => {
                match d.choice {
                    Choice::Named { exact, list } => {
                        assert_eq(exact, { id: 2, name: "beta" });
                        assert_eq(list, [{ id: 1, name: "alpha" }]);
                    }
                    _ => assert(false, "expected Named"),
                }
            }
        }
    } params {
        "empty": 0,
        "pair": 1,
        "named": 2,
    }

    test assert_err_and_savepoint_recovery() using extended {
        assert_err(get_one(999));
        assert_err(get_one_all());
        assert_eq(get_one(2), { id: 2, name: "beta" });
        seed items { { id: 4, name: "delta", pos: 40 } };
        assert_eq(get_one(4), { id: 4, name: "delta" });
    }

    test isolation_check() using extended {
        assert_err(get_one(4));
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_empty_record_query_in_suite() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::items;
query q() { items.map(\_ -> {}) }
suite s {
    db d { items { { id: 1 }, { id: 2 } } }
    test empty_records() using d {
        assert_eq(len(q()), 2);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);
}

#[test]
fn parity_mysql_planner_query_value_materialize_live() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL);";
    let src = r#"
import schema::items;
type Row = { id: int, name: text };
struct Bundle { all: rel Row, head: First<Row>, exact: One<Row> }
query bundle(target: int) -> Bundle {
    let base = items.sort(:id asc).map(\i -> { id: i.id, name: i.name });
    Bundle { all: base, head: base.first(), exact: base.filter(\r -> r.id == target).one() }
}
"#;
    let Some(md) = MariaDbGuard::new(&[ddl]) else {
        return;
    };
    let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
    let module = rpcql_compiler::compile(src, &cat, &MariadbDialect)
        .unwrap()
        .module;
    let planned = MysqlPlanner::new()
        .plan_query_value(&module, "bundle", vec![Value::Scalar(MysqlScalar::Int(2))])
        .unwrap();
    let mut conn = md.connect();
    conn.query_drop("INSERT INTO items VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    let mut slot_rows = Vec::new();
    for slot in &planned.queries {
        let params: Vec<mysql::Value> = slot
            .sql
            .params
            .iter()
            .map(|p| match p {
                Some(MysqlScalar::Int(i)) => mysql::Value::Int(*i),
                _ => panic!("unexpected param {p:?}"),
            })
            .collect();
        let rows: Vec<mysql::Row> = conn.exec(&slot.sql.sql, params).unwrap();
        let json_rows: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.get::<i64, _>("id").unwrap(),
                    "name": r.get::<String, _>("name").unwrap(),
                })
            })
            .collect();
        slot_rows.push(json_rows);
    }
    let mat = planned.materialize("bundle", slot_rows).unwrap();
    assert_eq!(
        mat,
        serde_json::json!({
            "all": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}],
            "head": {"id": 1, "name": "a"},
            "exact": {"id": 2, "name": "b"},
        })
    );
}

#[test]
fn parity_live_schema_verification_pg_and_mariadb() {
    let ddl = "CREATE TABLE widgets (id BIGINT PRIMARY KEY, name TEXT NOT NULL, extra BIGINT);";
    let src = "import schema::widgets; query q() { widgets.map(\\w -> { id: w.id, name: w.name }) }";

    if let Some(pg) = PgSchemaGuard::new(ddl) {
        let cat = PgDialect.load_schema_ddl(ddl).unwrap();
        let module = rpcql_compiler::compile(src, &cat, &PgDialect)
            .unwrap()
            .module;
        let mut c = pg.connect();
        let tables: &[&str] = &["widgets"];
        let rows = c.query(PG_INTROSPECT_SQL, &[&tables]).unwrap();
        let cols: Vec<PgColumnInfo> = rows
            .into_iter()
            .map(|r| PgColumnInfo {
                table: r.get(0),
                column: r.get(1),
                type_name: r.get(2),
                is_enum: r.get(3),
                not_null: r.get(4),
            })
            .collect();
        verify_module_pg_schema(&module, &cols).expect("PG live schema verification");
    }

    if let Some(md) = MariaDbGuard::new(&[ddl]) {
        let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
        let module = rpcql_compiler::compile(src, &cat, &MariadbDialect)
            .unwrap()
            .module;
        let mut c = md.connect();
        let rows: Vec<mysql::Row> = c.query(MYSQL_INTROSPECT_SQL).unwrap();
        let cols: Vec<MysqlColumnInfo> = rows
            .into_iter()
            .map(|r| MysqlColumnInfo {
                table: r.get::<String, _>(0).unwrap(),
                column: r.get::<String, _>(1).unwrap(),
                data_type: r.get::<String, _>(2).unwrap(),
                column_type: r.get::<String, _>(3).unwrap(),
                not_null: r.get::<i64, _>(4).unwrap() != 0,
            })
            .collect();
        verify_module_mysql_schema(&module, &cols).expect("MariaDB live schema verification");
    }
}

#[test]
fn bug_pg_test_runner_conflates_json_null_with_sql_null() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, j JSON NOT NULL, mj JSONB);";
    let src = r#"
import schema::t;
query q_nn() { t.sort(:id asc).map(\r -> { id: r.id, j: r.j }) }
query q_opt() { t.sort(:id asc).map(\r -> { id: r.id, mj: r.mj }) }
suite s {
    db d { t { { id: 1, j: cast("null", json), mj: cast("null", jsonb) } } }
    test non_null_json_null() using d {
        assert_eq(q_nn(), [{ id: 1, j: cast("null", json) }]);
    }
    test maybe_jsonb_null() using d {
        assert_eq(q_opt(), [{ id: 1, mj: cast("null", jsonb) }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

#[test]
fn bug_pg_test_runner_numeric_loses_scale_via_json_f64() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, n NUMERIC(10, 2) NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, n: r.n }) }
suite s {
    db d { t { { id: 1, n: cast("10.00", numeric) } } }
    test preserves_numeric_scale() using d {
        assert_eq(q(), [{ id: 1, n: cast("10.00", numeric) }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

#[test]
fn bug_pg_test_runner_rejects_non_finite_float8() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, f DOUBLE PRECISION NOT NULL);";
    let src = r#"
import schema::t;
query q() { t.sort(:id asc).map(\r -> { id: r.id, f: r.f }) }
suite s {
    db d { t { { id: 1, f: cast("Infinity", float8) }, { id: 2, f: cast("NaN", float8) } } }
    test reads_special_floats() using d {
        assert_eq(len(q()), 2);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

#[test]
fn bug_pg_and_mysql_test_runner_evaluates_params_before_filter() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::items;
suite s {
    test bad_param(x: int) { assert_eq(x, 1); } params { "boom": 1 / 0 }
    test good() { assert(true); }
}
"#;
    let mut failures = Vec::new();
    for b in [Backend::Postgres, Backend::Mariadb, Backend::Mysql] {
        if let Some(res) = run_suite_cli(b, ddl, src, Some("good"))
            && !res.success
        {
            failures.push(format!("[{}] {}", b.name(), res.stderr.trim()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ============================================================================
// lock_for_update / lock_for_share
// ============================================================================

#[test]
fn parity_row_locking_compile_and_suite_execution() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY, state TEXT NOT NULL);";
    for clause in [
        "lock_for_update()",
        "lock_for_update(nowait)",
        "lock_for_update(skip_locked)",
        "lock_for_share()",
        "lock_for_share(nowait)",
        "lock_for_share(skip_locked)",
    ] {
        let src = format!(
            "import schema::jobs; query q() {{ jobs.map(\\j -> {{ id: j.id }}).{clause} }}"
        );
        assert!(
            run_compile_only(Backend::Sqlite, ddl, &src).is_err(),
            "sqlite must reject {clause}"
        );
    }
    for clause in ["lock_for_share(nowait)", "lock_for_share(skip_locked)"] {
        let src = format!(
            "import schema::jobs; query q() {{ jobs.map(\\j -> {{ id: j.id }}).{clause} }}"
        );
        assert!(run_compile_only(Backend::Mariadb, ddl, &src).is_err());
        assert!(run_compile_only(Backend::Postgres, ddl, &src).is_ok());
        assert!(run_compile_only(Backend::Mysql, ddl, &src).is_ok());
    }

    let src = r#"
import schema::jobs;
query q_upd() { jobs.filter(\j -> j.id == 1).map(\j -> { id: j.id }).lock_for_update() }
query q_upd_nw() { jobs.filter(\j -> j.id == 1).map(\j -> { id: j.id }).lock_for_update(nowait) }
query q_upd_sl() { jobs.sort(:id asc).map(\j -> { id: j.id }).first().lock_for_update(skip_locked) }
query q_sh() { jobs.filter(\j -> j.id == 1).map(\j -> { id: j.id }).one().lock_for_share() }
suite s {
    db d { jobs { { id: 1, state: "ready" }, { id: 2, state: "ready" } } }
    test locks_execute_in_suite() using d {
        assert_eq(q_upd(), [{ id: 1 }]);
        assert_eq(q_upd_nw(), [{ id: 1 }]);
        assert_eq(q_upd_sl(), { id: 1 });
        assert_eq(q_sh(), { id: 1 });
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres, Backend::Mariadb, Backend::Mysql], ddl, src);
}

#[test]
fn live_two_conn_row_locking_postgres() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);";
    let src = r#"
import schema::jobs;
query lock_one(id: int) { jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).lock_for_update() }
query lock_one_nw(id: int) { jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).lock_for_update(nowait) }
query lock_skip() { jobs.sort(:id asc).map(\j -> { id: j.id }).limit(1).lock_for_update(skip_locked) }
query lock_skip_mapped() { jobs.sort(:id asc).limit(1).map(\j -> { id: j.id }).lock_for_update(skip_locked) }
query lock_sh(id: int) { jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).lock_for_share() }
"#;
    let Some(pg) = PgSchemaGuard::new(ddl) else {
        return;
    };
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let out = rpcql_compiler::compile(src, &cat, &PgDialect).unwrap();
    let interp = Interpreter::new(&out.module, &PgRuntime);
    let lower_pg = |name: &str, args: Vec<Value<PgScalar>>| {
        let ev = interp.eval_query(name, args).unwrap();
        let shapes: Vec<ParamShape> = ev.params.iter().map(ParamShape::from_value).collect();
        PgDialect.lower_to_sql(&ev.graph, &shapes).unwrap().sql
    };
    let mut c1 = pg.connect();
    let mut c2 = pg.connect();
    c1.batch_execute("INSERT INTO jobs VALUES (1, 10), (2, 20);")
        .unwrap();

    let sql_u = lower_pg("lock_one", vec![Value::Scalar(PgScalar::Int(1))]);
    let sql_nw = lower_pg("lock_one_nw", vec![Value::Scalar(PgScalar::Int(1))]);
    let sql_sl = lower_pg("lock_skip", vec![]);
    let sql_sl_map = lower_pg("lock_skip_mapped", vec![]);
    let sql_sh = lower_pg("lock_sh", vec![Value::Scalar(PgScalar::Int(1))]);

    c1.batch_execute("BEGIN;").unwrap();
    assert_eq!(c1.query_one(&sql_u, &[&1_i64]).unwrap().get::<_, i64>(0), 1);

    c2.batch_execute("BEGIN;").unwrap();
    let nw_err = c2.query_one(&sql_nw, &[&1_i64]).expect_err("NOWAIT must fail");
    assert!(nw_err.as_db_error().is_some_and(|e| e.code().code() == "55P03"));
    c2.batch_execute("ROLLBACK; BEGIN;").unwrap();
    assert_eq!(c2.query_one(&sql_sl, &[]).unwrap().get::<_, i64>(0), 2);
    c2.batch_execute("ROLLBACK; BEGIN;").unwrap();
    assert_eq!(c2.query_one(&sql_sl_map, &[]).unwrap().get::<_, i64>(0), 2);
    c2.batch_execute("ROLLBACK;").unwrap();
    c1.batch_execute("ROLLBACK;").unwrap();

    c1.batch_execute("BEGIN;").unwrap();
    c1.query_one(&sql_sh, &[&1_i64]).unwrap();
    c2.batch_execute("BEGIN;").unwrap();
    c2.query_one(&sql_sh, &[&1_i64]).unwrap();
    assert!(c2.query_one(&sql_nw, &[&1_i64]).is_err());
    c2.batch_execute("ROLLBACK;").unwrap();
    c1.batch_execute("ROLLBACK;").unwrap();
}

#[test]
fn bug_mariadb_row_locking_silently_ignored_on_derived_tables() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY, val BIGINT NOT NULL) ENGINE=InnoDB;";
    let src = r#"
import schema::jobs;
query lock_one(id: int) { jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).lock_for_update() }
query lock_one_nw(id: int) { jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).lock_for_update(nowait) }
query lock_skip() { jobs.sort(:id asc).map(\j -> { id: j.id }).limit(1).lock_for_update(skip_locked) }
"#;
    let Some(md) = MariaDbGuard::new(&[ddl]) else {
        return;
    };
    let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
    let out = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap();
    let interp = Interpreter::new(&out.module, &MysqlRuntime);
    let lower_md = |name: &str, args: Vec<Value<MysqlScalar>>| {
        let ev = interp.eval_query(name, args).unwrap();
        let shapes: Vec<ParamShape> = ev.params.iter().map(ParamShape::from_value).collect();
        MariadbDialect.lower_to_sql(&ev.graph, &shapes).unwrap().sql
    };
    let sql_u = lower_md("lock_one", vec![Value::Scalar(MysqlScalar::Int(1))]);
    let sql_nw = lower_md("lock_one_nw", vec![Value::Scalar(MysqlScalar::Int(1))]);
    let sql_sl = lower_md("lock_skip", vec![]);

    let mut c1 = md.connect();
    let mut c2 = md.connect();
    c1.query_drop("INSERT INTO jobs VALUES (1, 10), (2, 20)")
        .unwrap();

    // Direct lock on c1 vs lowered NOWAIT / SKIP LOCKED on c2.
    c1.query_drop("START TRANSACTION").unwrap();
    let _: Option<i64> = c1
        .exec_first("SELECT id FROM jobs WHERE id = 1 FOR UPDATE", ())
        .unwrap();
    c2.query_drop("START TRANSACTION").unwrap();
    let nw_res: Result<Option<i64>, _> = c2.exec_first(&sql_nw, (1_i64,));
    let sl_res: Option<i64> = c2.exec_first(&sql_sl, ()).unwrap();
    c2.query_drop("ROLLBACK").unwrap();
    c1.query_drop("ROLLBACK").unwrap();

    // Lowered lock on c1 vs direct NOWAIT on c2.
    c1.query_drop("START TRANSACTION").unwrap();
    let _: Option<i64> = c1.exec_first(&sql_u, (1_i64,)).unwrap();
    c2.query_drop("START TRANSACTION").unwrap();
    let direct_nw: Result<Option<i64>, _> =
        c2.exec_first("SELECT id FROM jobs WHERE id = 1 FOR UPDATE NOWAIT", ());
    c2.query_drop("ROLLBACK").unwrap();
    c1.query_drop("ROLLBACK").unwrap();

    assert!(nw_res.is_err(), "lowered NOWAIT must fail; got {nw_res:?} for {sql_nw}");
    assert_eq!(sl_res, Some(2), "lowered SKIP LOCKED must return row 2; sql={sql_sl}");
    assert!(direct_nw.is_err(), "lowered FOR UPDATE must hold row lock; c2 got {direct_nw:?}");
}

// ============================================================================
// Scalar escaping (quotes, backslashes, unicode, blobs/base64, special floats)
// ============================================================================

#[test]
fn parity_scalar_escaping_unicode_and_blobs() {
    let ddl_for = |b: Backend| match b {
        Backend::Postgres => {
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, s TEXT NOT NULL, b BYTEA NOT NULL, f DOUBLE PRECISION NOT NULL);"
        }
        Backend::Sqlite | Backend::Mariadb | Backend::Mysql => {
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, s TEXT NOT NULL, b BLOB NOT NULL, f DOUBLE PRECISION NOT NULL);"
        }
    };
    let src = r#"
import schema::docs;

query all_docs() {
    docs.sort(:id asc).map(\d -> { id: d.id, s: d.s, b: d.b, f: d.f })
}

query find_param(needle: text) {
    docs.filter(\d -> d.s == needle).sort(:id asc).map(\d -> { id: d.id })
}

query find_lit_quote() {
    docs.filter(\d -> d.s == "it's ''quoted''").map(\d -> { id: d.id })
}

query find_lit_backslash() {
    docs.filter(\d -> d.s == "c:\\tmp\\x'y\\").map(\d -> { id: d.id })
}

query find_lit_dollar() {
    docs.filter(\d -> d.s == "$$ $tag$ ; -- /* */ # % _ ? $1").map(\d -> { id: d.id })
}

query neg_zero_eq() {
    docs.filter(\d -> d.f == 0.0).sort(:id asc).map(\d -> { id: d.id })
}

query neg_zero_distinct() {
    docs.filter(\d -> d.id in [5, 6]).map(\d -> { f: d.f }).distinct()
}

query script_inf_param() {
    let big = 1e308 * 10.0;
    docs.filter(\d -> d.f < big && d.id == 1).map(\d -> { id: d.id })
}

suite s {
    db d {
        docs {
            { id: 1, s: "it's ''quoted''",                 b: cast("", __BLOB__),      f: 0.5 },
            { id: 2, s: "c:\\tmp\\x'y\\",                  b: cast("abc", __BLOB__),   f: -0.5 },
            { id: 3, s: "$$ $tag$ ; -- /* */ # % _ ? $1",  b: cast("café", __BLOB__),  f: 1.25 },
            { id: 4, s: "line1\nline2\r\ntab\tend `\"`",   b: cast("\\x00", __BLOB__), f: 1e100 },
            { id: 5, s: "café 日本語 🦀 αβγ привет",        b: cast("x", __BLOB__),     f: -0.0 },
            { id: 6, s: "NULL",                            b: cast("y", __BLOB__),     f: 0.0 },
            { id: 7, s: "",                                b: cast("z", __BLOB__),     f: -1e-100 },
        }
    }

    test escaping_and_unicode_roundtrip() using d {
        assert_eq(all_docs(), [
            { id: 1, s: "it's ''quoted''",                 b: cast("", __BLOB__),      f: 0.5 },
            { id: 2, s: "c:\\tmp\\x'y\\",                  b: cast("abc", __BLOB__),   f: -0.5 },
            { id: 3, s: "$$ $tag$ ; -- /* */ # % _ ? $1",  b: cast("café", __BLOB__),  f: 1.25 },
            { id: 4, s: "line1\nline2\r\ntab\tend `\"`",   b: cast("\\x00", __BLOB__), f: 1e100 },
            { id: 5, s: "café 日本語 🦀 αβγ привет",        b: cast("x", __BLOB__),     f: -0.0 },
            { id: 6, s: "NULL",                            b: cast("y", __BLOB__),     f: 0.0 },
            { id: 7, s: "",                                b: cast("z", __BLOB__),     f: -1e-100 },
        ]);
        assert_eq(find_lit_quote(), [{ id: 1 }]);
        assert_eq(find_lit_backslash(), [{ id: 2 }]);
        assert_eq(find_lit_dollar(), [{ id: 3 }]);
        assert_eq(find_param("it's ''quoted''"), [{ id: 1 }]);
        assert_eq(find_param("c:\\tmp\\x'y\\"), [{ id: 2 }]);
        assert_eq(find_param("line1\nline2\r\ntab\tend `\"`"), [{ id: 4 }]);
        assert_eq(find_param("café 日本語 🦀 αβγ привет"), [{ id: 5 }]);
        assert_eq(find_param("NULL"), [{ id: 6 }]);
        assert_eq(find_param(""), [{ id: 7 }]);
        assert_eq(neg_zero_eq(), [{ id: 5 }, { id: 6 }]);
        assert_eq(len(neg_zero_distinct()), 1);
        assert_eq(script_inf_param(), [{ id: 1 }]);
    }
}
"#;
    assert_suite_passes_ddl_map(&Backend::ALL, ddl_for, src);
}

#[test]
fn parity_blob_decode_and_binary_roundtrip_across_backends() {
    let raw = vec![0x00_u8, 0x01, 0x7f, 0x80, 0xfe, 0xff];
    let hex = serde_json::json!("\\x00017f80feff");
    let b64 = serde_json::json!("AAF/gP7/");

    let sq_ddl = "CREATE TABLE b (id INTEGER PRIMARY KEY, data BLOB NOT NULL);";
    let sq_cat = SqliteDialect.load_schema_ddl(sq_ddl).unwrap();
    let sq_mod = rpcql_compiler::compile(
        "import schema::b; query q(x: blob) { b.filter(\\r -> r.data == x).map(\\r -> { id: r.id }) }",
        &sq_cat,
        &SqliteDialect,
    )
    .unwrap()
    .module;
    let sq_params = &sq_mod.queries[0].named_params;
    assert_eq!(
        rpcql_sqlite::decode_args_json(&sq_mod, "query", "q", sq_params, &serde_json::json!([hex]))
            .unwrap(),
        vec![Value::Scalar(SqliteScalar::Blob(raw.clone()))]
    );
    assert_eq!(
        rpcql_sqlite::decode_args_json(&sq_mod, "query", "q", sq_params, &serde_json::json!([b64]))
            .unwrap(),
        vec![Value::Scalar(SqliteScalar::Blob(raw.clone()))]
    );

    let pg_ddl = "CREATE TABLE b (id BIGINT PRIMARY KEY, data BYTEA NOT NULL);";
    let pg_cat = PgDialect.load_schema_ddl(pg_ddl).unwrap();
    let pg_mod = rpcql_compiler::compile(
        "import schema::b; query q(x: bytea) { b.filter(\\r -> r.data == x).map(\\r -> { id: r.id, data: r.data }) }",
        &pg_cat,
        &PgDialect,
    )
    .unwrap()
    .module;
    let pg_args = rpcql_pg::decode_query_args_json(
        &pg_mod,
        &pg_mod.queries[0],
        &serde_json::json!([hex]),
    )
    .unwrap();
    assert_eq!(pg_args, vec![Value::Scalar(PgScalar::Bytea(raw.clone()))]);
    if let Some(pg) = PgSchemaGuard::new(pg_ddl) {
        let mut c = pg.connect();
        c.execute("INSERT INTO b VALUES (1, $1)", &[&raw]).unwrap();
        let ev = Interpreter::new(&pg_mod, &PgRuntime)
            .eval_query("q", pg_args)
            .unwrap();
        let shapes: Vec<ParamShape> = ev.params.iter().map(ParamShape::from_value).collect();
        let sq = PgDialect.lower_to_sql(&ev.graph, &shapes).unwrap();
        let row = c.query_one(&sq.sql, &[&raw]).unwrap();
        assert_eq!(row.get::<_, i64>("id"), 1);
        assert_eq!(row.get::<_, Vec<u8>>("data"), raw);
    }

    let my_ddl = "CREATE TABLE b (id BIGINT PRIMARY KEY, data BLOB NOT NULL);";
    let my_cat = MariadbDialect.load_schema_ddl(my_ddl).unwrap();
    let my_mod = rpcql_compiler::compile(
        "import schema::b; query q(x: blob) { b.filter(\\r -> r.data == x).map(\\r -> { id: r.id, data: r.data }) }",
        &my_cat,
        &MariadbDialect,
    )
    .unwrap()
    .module;
    let my_args_hex = rpcql_mysql::runtime::decode_args_json(
        &my_mod,
        "query",
        "q",
        &my_mod.queries[0].named_params,
        &serde_json::json!([hex]),
    )
    .unwrap();
    let my_args_b64 = rpcql_mysql::runtime::decode_args_json(
        &my_mod,
        "query",
        "q",
        &my_mod.queries[0].named_params,
        &serde_json::json!([b64]),
    )
    .unwrap();
    assert_eq!(
        my_args_hex,
        vec![Value::Scalar(MysqlScalar::Blob(raw.clone()))]
    );
    assert_eq!(my_args_b64, my_args_hex);
    if let Some(md) = MariaDbGuard::new(&[my_ddl]) {
        let mut c = md.connect();
        c.exec_drop("INSERT INTO b VALUES (1, ?)", (raw.clone(),))
            .unwrap();
        let planned = MysqlPlanner::new()
            .plan_query(&my_mod, "q", my_args_hex)
            .unwrap();
        let row: mysql::Row = c
            .exec_first(&planned.sql, (raw.clone(),))
            .unwrap()
            .unwrap();
        assert_eq!(row.get::<i64, _>("id"), Some(1));
        assert_eq!(row.get::<Vec<u8>, _>("data"), Some(raw));
    }
}

#[test]
fn parity_mysql_ddl_statement_splitting_with_semicolons() {
    let ddl = r#"
-- comment ; with semicolon
# hash comment ;
/* block ; comment */
CREATE TABLE `a``;b` (id BIGINT PRIMARY KEY, s TEXT DEFAULT 'x;y');
"#;
    let src = "suite s { test ok() { assert(true); } }";
    assert_suite_passes_on(&[Backend::Mariadb], ddl, src);
}

#[test]
fn bug_sqlite_and_mysql_emit_bare_non_finite_float_literals() {
    let rec_x = |ty_name: &str| {
        RecordType::new(BTreeMap::from([("x".to_string(), Type::scalar(ty_name))]))
    };
    let make_graph = |ty_name: &str, f: f64| RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "t".to_string(),
                },
                row_type: Type::Record(RecordType::new(BTreeMap::from([(
                    "id".to_string(),
                    Type::int(),
                )]))),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(vec![(
                            "x".to_string(),
                            ScalarIr {
                                kind: ScalarIrKind::Literal(Literal::Float(f)),
                                ty: Type::scalar(ty_name),
                            },
                        )]),
                        ty: Type::Record(rec_x(ty_name)),
                    },
                },
                row_type: Type::Record(rec_x(ty_name)),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    for (label, res) in [
        ("sqlite NaN", SqliteDialect.lower_to_sql(&make_graph("real", f64::NAN), &[])),
        ("sqlite Inf", SqliteDialect.lower_to_sql(&make_graph("real", f64::INFINITY), &[])),
        ("mysql NaN", MysqlDialect.lower_to_sql(&make_graph("float8", f64::NAN), &[])),
        ("mariadb Inf", MariadbDialect.lower_to_sql(&make_graph("float8", f64::INFINITY), &[])),
    ] {
        if let Ok(q) = res {
            assert!(
                !q.sql.contains("NaN AS") && !q.sql.contains("inf AS"),
                "{label} emitted bare non-finite literal: {}",
                q.sql
            );
        }
    }
}

#[test]
fn parity_filter_join_and_exclude_join_preserve_sort_order() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, score BIGINT, grp TEXT NOT NULL);
CREATE TABLE keep (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL);
CREATE TABLE drop_list (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL);
CREATE TABLE events (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, score BIGINT NOT NULL, label TEXT NOT NULL);
"#;
    let src = r#"
import schema::users;
import schema::keep;
import schema::drop_list;
import schema::events;

fn non_null_users() -> rel rowof(users) {
    users.filter(\u -> !is_unknown(u.score))
}

query sort_then_filter_join() {
    non_null_users()
        .sort(:score desc)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { u.id, u.score, u.grp })
}

query sort_then_exclude_join() {
    non_null_users()
        .sort(:score desc)
        .exclude_join(drop_list, \(u, d) -> u.id == d.user_id)
        .map(\u -> { u.id, u.score, u.grp })
}

query sort_limit_then_filter_join() {
    non_null_users()
        .sort(:score desc)
        .limit(3)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { id: u.id })
}

query sort_offset_then_filter_join() {
    non_null_users()
        .sort(:score desc)
        .offset(1)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { id: u.id })
}

query sort_map_drop_then_filter_join() {
    non_null_users()
        .sort(:score desc)
        .map(\u -> { u.id })
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
}

query sort_map_overwrite_then_filter_join() {
    non_null_users()
        .sort(:score desc)
        .map(\u -> { id: u.id, score: -u.score })
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
}

query sort_filter_join_then_map_drop() {
    non_null_users()
        .sort(:score desc)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { u.id })
}

query sort_filter_join_then_exclude_join() {
    non_null_users()
        .sort(:score desc)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .exclude_join(drop_list, \(u, d) -> u.id == d.user_id)
        .map(\u -> { u.id })
}

query sort_unknowns_first_filter_join() {
    users
        .sort(:score desc unknowns_first, :id asc)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { u.id })
}

query sort_unknowns_last_filter_join() {
    users
        .sort(:score desc unknowns_last, :id asc)
        .filter_join(keep, \(u, k) -> u.id == k.user_id)
        .map(\u -> { u.id })
}

query sort_unknowns_first_exclude_join() {
    users
        .sort(:score desc unknowns_first, :id asc)
        .exclude_join(drop_list, \(u, d) -> u.id == d.user_id)
        .map(\u -> { u.id })
}

query sort_unknowns_last_exclude_join() {
    users
        .sort(:score desc unknowns_last, :id asc)
        .exclude_join(drop_list, \(u, d) -> u.id == d.user_id)
        .map(\u -> { u.id })
}

query sort_filter_join_distinct_labels() {
    events
        .sort(:score desc)
        .filter_join(keep, \(e, k) -> e.user_id == k.user_id)
        .map(\e -> { e.label })
        .distinct()
}

query sort_filter_join_distinct_full() {
    events
        .map(\e -> { e.user_id, e.score, e.label })
        .sort(:score desc)
        .filter_join(keep, \(e, k) -> e.user_id == k.user_id)
        .distinct()
}

suite s {
    db d {
        users {
            // Non-null sorted by score desc: 3 (50), 1 (40), 5 (30), 2 (20), 4 (10).
            { id: 1, score: 40, grp: "a" },
            { id: 2, score: 20, grp: "b" },
            { id: 3, score: 50, grp: "a" },
            { id: 4, score: 10, grp: "b" },
            { id: 5, score: 30, grp: "a" },
            { id: 6, score: unknown, grp: "c" },
            { id: 7, score: unknown, grp: "c" },
        }
        keep {
            // Duplicate matches verify semi-join does not duplicate or scramble order.
            { id: 101, user_id: 2 },
            { id: 102, user_id: 3 },
            { id: 103, user_id: 3 },
            { id: 104, user_id: 4 },
            { id: 105, user_id: 5 },
            { id: 106, user_id: 6 },
            { id: 107, user_id: 7 },
        }
        drop_list {
            { id: 201, user_id: 5 },
            { id: 202, user_id: 4 },
            { id: 203, user_id: 6 },
        }
        events {
            // Distinct labels in score desc order after filtering by keep: "top", "mid", "low".
            { id: 1, user_id: 4, score: 10, label: "low" },
            { id: 2, user_id: 3, score: 50, label: "top" },
            { id: 3, user_id: 2, score: 20, label: "mid" },
            { id: 4, user_id: 3, score: 50, label: "top" },
            { id: 5, user_id: 5, score: 30, label: "mid" },
            { id: 6, user_id: 1, score: 99, label: "ignored" },
        }
    }

    test preserves_order_across_shapes() using d {
        assert_eq(sort_then_filter_join(), [
            { id: 3, score: 50, grp: "a" },
            { id: 5, score: 30, grp: "a" },
            { id: 2, score: 20, grp: "b" },
            { id: 4, score: 10, grp: "b" },
        ]);
        assert_eq(sort_then_exclude_join(), [
            { id: 3, score: 50, grp: "a" },
            { id: 1, score: 40, grp: "a" },
            { id: 2, score: 20, grp: "b" },
        ]);
        // Top 3 non-null are 3 (50), 1 (40), 5 (30); user 1 is not in keep, leaving 3 then 5.
        assert_eq(sort_limit_then_filter_join(), [{ id: 3 }, { id: 5 }]);
        // Offset 1 drops user 3 (50) before filtering, leaving 5, 2, 4.
        assert_eq(sort_offset_then_filter_join(), [{ id: 5 }, { id: 2 }, { id: 4 }]);
        assert_eq(sort_map_drop_then_filter_join(), [{ id: 3 }, { id: 5 }, { id: 2 }, { id: 4 }]);
        assert_eq(sort_map_overwrite_then_filter_join(), [
            { id: 3, score: -50 },
            { id: 5, score: -30 },
            { id: 2, score: -20 },
            { id: 4, score: -10 },
        ]);
        assert_eq(sort_filter_join_then_map_drop(), [{ id: 3 }, { id: 5 }, { id: 2 }, { id: 4 }]);
        assert_eq(sort_filter_join_then_exclude_join(), [{ id: 3 }, { id: 2 }]);
        assert_eq(sort_unknowns_first_filter_join(), [
            { id: 6 },
            { id: 7 },
            { id: 3 },
            { id: 5 },
            { id: 2 },
            { id: 4 },
        ]);
        assert_eq(sort_unknowns_last_filter_join(), [
            { id: 3 },
            { id: 5 },
            { id: 2 },
            { id: 4 },
            { id: 6 },
            { id: 7 },
        ]);
        assert_eq(sort_unknowns_first_exclude_join(), [
            { id: 7 },
            { id: 3 },
            { id: 1 },
            { id: 2 },
        ]);
        assert_eq(sort_unknowns_last_exclude_join(), [
            { id: 3 },
            { id: 1 },
            { id: 2 },
            { id: 7 },
        ]);
        assert_bag_eq(sort_filter_join_distinct_labels(), [
            { label: "top" },
            { label: "mid" },
            { label: "low" },
        ]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);

    // PostgreSQL preserves order through `distinct()` via DISTINCT ON + ROW_NUMBER().
    let pg_distinct_src = format!(
        "{src}\n{}",
        r#"
suite pg_distinct {
    db d {
        users { { id: 1, score: 1, grp: "a" } }
        keep {
            { id: 1, user_id: 2 },
            { id: 2, user_id: 3 },
            { id: 3, user_id: 4 },
            { id: 4, user_id: 5 },
        }
        drop_list { { id: 1, user_id: 99 } }
        events {
            { id: 1, user_id: 4, score: 10, label: "low" },
            { id: 2, user_id: 3, score: 50, label: "top" },
            { id: 3, user_id: 2, score: 20, label: "mid" },
            { id: 4, user_id: 3, score: 50, label: "top" },
            { id: 5, user_id: 5, score: 30, label: "mid" },
            { id: 6, user_id: 1, score: 99, label: "ignored" },
        }
    }

    test distinct_preserves_order() using d {
        assert_eq(sort_filter_join_distinct_labels(), [
            { label: "top" },
            { label: "mid" },
            { label: "low" },
        ]);
        assert_eq(sort_filter_join_distinct_full(), [
            { user_id: 3, score: 50, label: "top" },
            { user_id: 5, score: 30, label: "mid" },
            { user_id: 2, score: 20, label: "mid" },
            { user_id: 4, score: 10, label: "low" },
        ]);
    }
}
"#
    );
    assert_suite_passes_on(&[Backend::Postgres], ddl, &pg_distinct_src);
}

#[test]
fn parity_returning_single_row_first_and_one_sqlite_pg() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, val BIGINT NOT NULL);";
    let base = r#"
import schema::items;

struct ItemIn { id: int, grp: text, val: int }

query all_items() {
    items.sort(:id asc).map(\r -> { r.id, r.grp, r.val })
}

modify ins_first(rows: List<ItemIn>) -> mod First<{ id: int, val: int }> {
    items.insert(rows).returning(\r -> { r.id, r.val }).first()
}

modify ins_one(rows: List<ItemIn>) -> mod One<{ id: int, val: int }> {
    items.insert(rows).returning(\r -> { r.id, r.val }).one()
}

modify upd_first(grp: text, delta: int) -> mod First<{ id: int, val: int }> {
    items
        .filter(\r -> r.grp == grp)
        .update(\r -> r { val: r.val + delta })
        .returning(\r -> { r.id, r.val })
        .first()
}

modify upd_one(grp: text, delta: int) -> mod One<{ id: int, val: int }> {
    items
        .filter(\r -> r.grp == grp)
        .update(\r -> r { val: r.val + delta })
        .returning(\r -> { r.id, r.val })
        .one()
}

modify del_first(grp: text) -> mod First<{ id: int, val: int }> {
    items
        .filter(\r -> r.grp == grp)
        .delete()
        .returning(\r -> { r.id, r.val })
        .first()
}

modify del_one(grp: text) -> mod One<{ id: int, val: int }> {
    items
        .filter(\r -> r.grp == grp)
        .delete()
        .returning(\r -> { r.id, r.val })
        .one()
}

modify upsert_nothing_first(id: int, grp: text, val: int) -> mod First<{ id: int, val: int }> {
    items.insert({ id, grp, val }).on_conflict(:id).returning(\r -> { r.id, r.val }).first()
}

modify upsert_nothing_one(id: int, grp: text, val: int) -> mod One<{ id: int, val: int }> {
    items.insert({ id, grp, val }).on_conflict(:id).returning(\r -> { r.id, r.val }).one()
}

modify upsert_many_first(rows: List<ItemIn>) -> mod First<{ id: int, val: int }> {
    items
        .insert(rows)
        .on_conflict(:id, \(e, x) -> e { val: e.val + x.val })
        .returning(\r -> { r.id, r.val })
        .first()
}

modify upsert_many_one(rows: List<ItemIn>) -> mod One<{ id: int, val: int }> {
    items
        .insert(rows)
        .on_conflict(:id, \(e, x) -> e { val: e.val + x.val })
        .returning(\r -> { r.id, r.val })
        .one()
}
"#;
    let shared_suite = format!(
        "{base}\n{}",
        r#"
suite s {
    db d {
        items {
            { id: 1, grp: "pair", val: 10 },
            { id: 2, grp: "pair", val: 20 },
            { id: 3, grp: "solo", val: 30 },
        }
    }

    test first_insert_update_delete_and_upsert() using d {
        let empty: List<ItemIn> = [];
        assert_eq(ins_first(empty), unknown);
        assert_eq(ins_first([ItemIn { id: 10, grp: "one", val: 100 }]), { id: 10, val: 100 });
        let two_ins = ins_first([
            ItemIn { id: 11, grp: "two", val: 110 },
            ItemIn { id: 12, grp: "two", val: 120 },
        ]);
        assert(!is_unknown(two_ins));
        assert_eq(two_ins, { id: 11, val: 110 });
        // Both rows must be persisted because `.first()` does not inject LIMIT.
        assert_eq(len(all_items()), 6);

        assert_eq(upd_first("missing", 5), unknown);
        assert_eq(upd_first("solo", 5), { id: 3, val: 35 });
        let two_upd = upd_first("pair", 1);
        assert(!is_unknown(two_upd));
        // Both rows in "pair" must be updated.
        assert_eq(all_items(), [
            { id: 1, grp: "pair", val: 11 },
            { id: 2, grp: "pair", val: 21 },
            { id: 3, grp: "solo", val: 35 },
            { id: 10, grp: "one", val: 100 },
            { id: 11, grp: "two", val: 110 },
            { id: 12, grp: "two", val: 120 },
        ]);

        assert_eq(upsert_nothing_first(1, "pair", 999), unknown);
        assert_eq(upsert_nothing_first(13, "new", 130), { id: 13, val: 130 });
        let two_ups = upsert_many_first([
            ItemIn { id: 3, grp: "solo", val: 5 },
            ItemIn { id: 14, grp: "new", val: 140 },
        ]);
        assert_eq(two_ups, { id: 3, val: 40 });
        assert_eq(all_items(), [
            { id: 1, grp: "pair", val: 11 },
            { id: 2, grp: "pair", val: 21 },
            { id: 3, grp: "solo", val: 40 },
            { id: 10, grp: "one", val: 100 },
            { id: 11, grp: "two", val: 110 },
            { id: 12, grp: "two", val: 120 },
            { id: 13, grp: "new", val: 130 },
            { id: 14, grp: "new", val: 140 },
        ]);

        assert_eq(del_first("missing"), unknown);
        assert_eq(del_first("one"), { id: 10, val: 100 });
        let two_del = del_first("two");
        assert(!is_unknown(two_del));
        // Both rows in "two" must be deleted.
        assert_eq(len(all_items()), 5);
    }

    test one_zero_and_single_row() using d {
        let empty: List<ItemIn> = [];
        assert_err(ins_one(empty));
        assert_eq(ins_one([ItemIn { id: 10, grp: "x", val: 100 }]), { id: 10, val: 100 });
        assert_err(upd_one("missing", 1));
        assert_eq(upd_one("solo", 7), { id: 3, val: 37 });
        assert_err(upsert_nothing_one(1, "pair", 99));
        assert_eq(upsert_many_one([ItemIn { id: 3, grp: "solo", val: 3 }]), { id: 3, val: 40 });
        assert_err(del_one("missing"));
        assert_eq(del_one("x"), { id: 10, val: 100 });
    }

    test one_insert_two_errors() using d {
        assert_err(ins_one([
            ItemIn { id: 20, grp: "z", val: 200 },
            ItemIn { id: 21, grp: "z", val: 210 },
        ]));
    }

    test one_update_two_errors() using d {
        assert_err(upd_one("pair", 50));
    }

    test one_delete_two_errors() using d {
        assert_err(del_one("pair"));
    }

    test one_upsert_two_errors() using d {
        assert_err(upsert_many_one([
            ItemIn { id: 1, grp: "pair", val: 5 },
            ItemIn { id: 2, grp: "pair", val: 5 },
        ]));
    }
}
"#
    );
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, &shared_suite);

    // On PostgreSQL, `one()` is enforced inside a statement savepoint so 2-row writes roll back.
    let pg_rollback_suite = format!(
        "{base}\n{}",
        r#"
suite pg_rb {
    db d {
        items {
            { id: 1, grp: "pair", val: 10 },
            { id: 2, grp: "pair", val: 20 },
        }
    }

    test two_row_one_rolls_back_via_savepoint() using d {
        let initial = all_items();
        assert_err(ins_one([
            ItemIn { id: 20, grp: "z", val: 200 },
            ItemIn { id: 21, grp: "z", val: 210 },
        ]));
        assert_eq(all_items(), initial);

        assert_err(upd_one("pair", 50));
        assert_eq(all_items(), initial);

        assert_err(del_one("pair"));
        assert_eq(all_items(), initial);

        assert_err(upsert_many_one([
            ItemIn { id: 1, grp: "pair", val: 5 },
            ItemIn { id: 99, grp: "new", val: 9 },
        ]));
        assert_eq(all_items(), initial);
    }
}
"#
    );
    assert_suite_passes_on(&[Backend::Postgres], ddl, &pg_rollback_suite);
}

#[test]
fn parity_mod_noop_polymorphic_across_backends() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);";
    let all_src = r#"
import schema::items;

query all_items() { items.sort(:id asc).map(\r -> { r.id, r.val }) }

modify noop_count() -> mod int { mod::noop }

modify cond_update(c: bool, id: int, val: int) {
    if c {
        items.filter(\r -> r.id == id).update(\r -> r { val: val })
    } else {
        mod::noop
    }
}

modify noop_first() -> mod First<{ id: int }> { mod::noop }
modify noop_rel() -> mod rel { id: int } { mod::noop }

suite s {
    db d {
        items { { id: 1, val: 10 } }
    }

    test noop_branches_and_poly_returns() using d {
        assert_eq(noop_count(), 0);
        assert_eq(all_items(), [{ id: 1, val: 10 }]);

        assert_eq(cond_update(false, 1, 99), 0);
        assert_eq(all_items(), [{ id: 1, val: 10 }]);

        assert_eq(cond_update(true, 1, 42), 1);
        assert_eq(all_items(), [{ id: 1, val: 42 }]);

        assert_eq(noop_first(), unknown);
        assert_eq(noop_rel(), []);
        assert_eq(all_items(), [{ id: 1, val: 42 }]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, all_src);

    let returning_src = r#"
import schema::items;

query all_items() { items.sort(:id asc).map(\r -> { r.id, r.val }) }

modify cond_ins_first(c: bool, id: int, val: int) {
    if c {
        items.insert({ id, val }).returning(\r -> { r.id, r.val }).first()
    } else {
        mod::noop
    }
}

modify cond_ins_rel(c: bool, id: int, val: int) {
    if c {
        items.insert({ id, val }).returning(\r -> { r.id, r.val })
    } else {
        mod::noop
    }
}

suite s {
    db d {
        items { { id: 1, val: 10 } }
    }

    test returning_if_else_noop() using d {
        assert_eq(cond_ins_first(false, 2, 20), unknown);
        assert_eq(all_items(), [{ id: 1, val: 10 }]);
        assert_eq(cond_ins_first(true, 2, 20), { id: 2, val: 20 });
        assert_eq(all_items(), [{ id: 1, val: 10 }, { id: 2, val: 20 }]);

        assert_eq(cond_ins_rel(false, 3, 30), []);
        assert_eq(all_items(), [{ id: 1, val: 10 }, { id: 2, val: 20 }]);
        assert_eq(cond_ins_rel(true, 3, 30), [{ id: 3, val: 30 }]);
        assert_eq(all_items(), [{ id: 1, val: 10 }, { id: 2, val: 20 }, { id: 3, val: 30 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Sqlite, Backend::Postgres], ddl, returning_src);

    for b in Backend::ALL {
        assert!(
            run_compile_only(
                b,
                ddl,
                "modify bad() -> mod One<{ id: int }> { mod::noop }",
            )
            .is_err(),
            "{}: expected mod::noop as mod One to fail",
            b.name()
        );
    }
}

#[test]
fn parity_insert_struct_shorthand_raw_ident_eq_and_rowof() {
    let ddl_for = |b: Backend| match b {
        Backend::Mysql | Backend::Mariadb => concat!(
            "CREATE TABLE orders (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL);\n",
            "CREATE TABLE `type` (id BIGINT PRIMARY KEY, `type` VARCHAR(64) NOT NULL);\n",
            "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(64) NOT NULL, secret VARCHAR(64) NOT NULL);\n",
        ),
        Backend::Sqlite | Backend::Postgres => concat!(
            "CREATE TABLE orders (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL);\n",
            "CREATE TABLE \"type\" (id BIGINT PRIMARY KEY, \"type\" TEXT NOT NULL);\n",
            "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT NOT NULL, secret TEXT NOT NULL);\n",
        ),
    };

    let all_src = r#"
import schema::orders;
import schema::r#type;
import schema::users;

struct NewOrder { id: int, amount: int }
struct Pair { a: int, b: Maybe<text> }
enum Tag { Empty, Val(Maybe<int>), Rec { x: int, y: Maybe<int> } }
struct EqChecks {
    pair_eq: bool,
    pair_ne: bool,
    enum_eq: bool,
    list_eq: bool,
    list_ne: bool,
    tuple_eq: bool,
    tuple_ne: bool,
    maybe_unk_eq: Maybe<bool>,
    maybe_unk_ne: Maybe<bool>,
    maybe_unk_some: Maybe<bool>,
}
type U = rowof(users);

fn sum_fields(r: NewOrder) -> int {
    r.id + r.amount
}

fn strip_secret(r: rel U) -> rel rowof(users) { -secret } {
    r.map(\u -> { u.id, u.name })
}

query all_orders() {
    orders.sort(:id asc).map(\o -> { o.id, o.amount })
}

query project_shorthand_text(name: text, secret: text) {
    users.filter(\u -> u.id == 1).map(\_u -> { name, secret })
}

query sorted_types() {
    r#type.sort(:r#type asc).map(\t -> { id: t.id, r#type: t.r#type })
}

query public_users() -> rel rowof(users) { -secret } {
    strip_secret(users.sort(:id asc))
}

query script_eq_checks() -> EqChecks {
    let p1 = Pair { a: 1, b: unknown };
    let p2 = Pair { a: 1, b: unknown };
    let p3 = Pair { a: 1, b: "x" };
    let t1 = Tag::Val(unknown);
    let t2 = Tag::Val(unknown);
    let r1 = Tag::Rec { x: 2, y: unknown };
    let r2 = Tag::Rec { x: 2, y: unknown };
    let l1: List<Maybe<int>> = [1, unknown];
    let l2: List<Maybe<int>> = [1, unknown];
    let l3: List<Maybe<int>> = [1, 2];
    let tup1: (int, Maybe<int>) = (7, unknown);
    let tup2: (int, Maybe<int>) = (7, unknown);
    let tup3: (int, Maybe<int>) = (7, 8);
    let m1: Maybe<Pair> = unknown;
    let m2: Maybe<Pair> = unknown;
    let m3: Maybe<Pair> = p1;
    EqChecks {
        pair_eq: p1 == p2,
        pair_ne: p1 != p3,
        enum_eq: t1 == t2 && t1 != Tag::Empty && r1 == r2,
        list_eq: l1 == l2,
        list_ne: l1 != l3,
        tuple_eq: tup1 == tup2,
        tuple_ne: tup1 != tup3,
        maybe_unk_eq: m1 == m2,
        maybe_unk_ne: m1 != m2,
        maybe_unk_some: m1 == m3,
    }
}

modify insert_order_struct(row: NewOrder) {
    orders.insert(row)
}

modify insert_order_struct_ignore(row: NewOrder) {
    orders.insert(row).on_conflict()
}

modify insert_order_shorthand(id: int, amount: int) {
    orders.insert({ id, amount })
}

modify insert_raw_type(id: int, val: text) {
    r#type.insert({ id, r#type: val })
}

suite s {
    db d {
        orders {
            { id: 1, amount: { let id = 2; let amount = 8; sum_fields(NewOrder { id, amount }) } },
        }
        r#type {
            { id: 2, r#type: "b" },
        }
        users {
            { id: 1, name: "alice", secret: "s3cr3t" },
            { id: 2, name: "bob", secret: "hush" },
        }
    }

    test struct_shorthand_raw_ident_eq_and_rowof() using d {
        assert_eq(insert_order_struct(NewOrder { id: 2, amount: 20 }), 1);
        assert_eq(insert_order_struct_ignore(NewOrder { id: 2, amount: 999 }), 0);
        assert_eq(insert_order_shorthand(3, 30), 1);

        let id = 4;
        let amount = 40;
        seed orders { { id, amount } };
        assert_eq(all_orders(), [
            { id: 1, amount: 10 },
            { id: 2, amount: 20 },
            { id: 3, amount: 30 },
            { id: 4, amount: 40 },
        ]);
        assert_eq(project_shorthand_text("override", "redacted"), [
            { name: "override", secret: "redacted" },
        ]);

        let one_rec = { id, };
        let blk_val = { id };
        assert_eq(one_rec, { id: 4 });
        assert_eq(blk_val, 4);

        seed r#type { { id: 1, r#type: "a" } };
        assert_eq(insert_raw_type(3, "c"), 1);
        assert_eq(sorted_types(), [
            { id: 1, r#type: "a" },
            { id: 2, r#type: "b" },
            { id: 3, r#type: "c" },
        ]);

        assert_eq(public_users(), [
            { id: 1, name: "alice" },
            { id: 2, name: "bob" },
        ]);

        assert_eq(script_eq_checks(), EqChecks {
            pair_eq: true,
            pair_ne: true,
            enum_eq: true,
            list_eq: true,
            list_ne: true,
            tuple_eq: true,
            tuple_ne: true,
            maybe_unk_eq: unknown,
            maybe_unk_ne: unknown,
            maybe_unk_some: unknown,
        });
        let p_a = Pair { a: 9, b: unknown };
        let p_b = Pair { a: 9, b: unknown };
        let m_unk: Maybe<Pair> = unknown;
        assert_eq(p_a == p_b, true);
        assert_eq(p_a != Pair { a: 9, b: "y" }, true);
        assert_eq(m_unk == m_unk, unknown);
        assert_eq(m_unk != p_a, unknown);
    }
}
"#;
    assert_suite_passes_ddl_map(&Backend::ALL, ddl_for, all_src);

    // Numeric bare shorthand `{ id, amount }` in `map` without a WHERE parameter runs on all backends.
    let map_int_shorthand_src = r#"
import schema::orders;

query project_shorthand(id: int, amount: int) {
    orders.filter(\o -> o.id == 2).map(\_o -> { id, amount })
}

suite s {
    db d { orders { { id: 2, amount: 20 } } }
    test map_int_shorthand() using d {
        assert_eq(project_shorthand(2, 77), [{ id: 2, amount: 77 }]);
    }
}
"#;
    assert_suite_passes_ddl_map(&Backend::ALL, ddl_for, map_int_shorthand_src);

    // Numeric bare shorthand `{ id, amount }` in `map` combined with a WHERE parameter runs on all backends.
    let map_int_filter_param_src = r#"
import schema::orders;

query project_shorthand(id: int, amount: int) {
    orders.filter(\o -> o.id == id).map(\_o -> { id, amount })
}

suite s {
    db d { orders { { id: 2, amount: 20 } } }
    test map_int_shorthand_with_filter_param() using d {
        assert_eq(project_shorthand(2, 77), [{ id: 2, amount: 77 }]);
    }
}
"#;
    assert_suite_passes_ddl_map(&Backend::ALL, ddl_for, map_int_filter_param_src);

    // SQLite & PG: `insert(struct)` with targeted `.on_conflict` and `.returning(...).first()/.one()`.
    let returning_src = r#"
import schema::orders;

struct NewOrder { id: int, amount: int }

modify upsert_first(row: NewOrder) -> mod First<{ id: int, amount: int }> {
    orders
        .insert(row)
        .on_conflict(:id, \(e, x) -> e { amount: e.amount + x.amount })
        .returning(\r -> { r.id, r.amount })
        .first()
}

modify upsert_one(row: NewOrder) -> mod One<{ id: int, amount: int }> {
    orders
        .insert(row)
        .on_conflict(:id, \(e, x) -> e { amount: e.amount + x.amount })
        .returning(\r -> { r.id, r.amount })
        .one()
}

modify upsert_skip_first(row: NewOrder) -> mod First<{ id: int, amount: int }> {
    orders.insert(row).on_conflict(:id).returning(\r -> { r.id, r.amount }).first()
}

suite s {
    db d {
        orders { { id: 1, amount: 10 } }
    }

    test struct_insert_on_conflict_returning() using d {
        assert_eq(upsert_first(NewOrder { id: 1, amount: 5 }), { id: 1, amount: 15 });
        assert_eq(upsert_one(NewOrder { id: 2, amount: 25 }), { id: 2, amount: 25 });
        assert_eq(upsert_skip_first(NewOrder { id: 1, amount: 999 }), unknown);
    }
}
"#;
    assert_suite_passes_ddl_map(&[Backend::Sqlite, Backend::Postgres], ddl_for, returning_src);

    // MySQL & MariaDB: `insert(struct)` with untargeted `.on_conflict(\(e, x) -> ...)`.
    let mysql_upsert_src = r#"
import schema::orders;

struct NewOrder { id: int, amount: int }

query all_orders() { orders.sort(:id asc).map(\o -> { o.id, o.amount }) }

modify upsert_order(row: NewOrder) {
    orders.insert(row).on_conflict(\(e, x) -> e { amount: e.amount + x.amount })
}

suite s {
    db d {
        orders { { id: 1, amount: 10 } }
    }

    test struct_insert_on_conflict_update() using d {
        let _ = upsert_order(NewOrder { id: 1, amount: 5 });
        let _ = upsert_order(NewOrder { id: 2, amount: 25 });
        assert_eq(all_orders(), [{ id: 1, amount: 15 }, { id: 2, amount: 25 }]);
    }
}
"#;
    assert_suite_passes_ddl_map(&[Backend::Mariadb, Backend::Mysql], ddl_for, mysql_upsert_src);

    // Confirm bare shorthand `{ id, amount }` in a `db` row parses as identifier lookup (not syntax error).
    let db_shorthand_run = run_suite_cli(
        Backend::Sqlite,
        ddl_for(Backend::Sqlite),
        "suite s { db d { orders { { id, amount } } } }",
        None,
    )
    .expect("sqlite suite run");
    assert!(
        !db_shorthand_run.success,
        "expected unbound identifier error for bare shorthand in db row"
    );
    assert!(
        db_shorthand_run.stderr.contains("id") && !db_shorthand_run.stderr.contains("expected `:`"),
        "expected identifier resolution rather than syntax error, got:\n{}",
        db_shorthand_run.stderr
    );
}

#[test]
fn parity_positional_param_order_across_clauses() {
    let ddl = "
        CREATE TABLE users (id BIGINT PRIMARY KEY, grp BIGINT NOT NULL, val BIGINT NOT NULL, name TEXT NOT NULL);
        CREATE TABLE quotas (grp BIGINT PRIMARY KEY, quota BIGINT NOT NULL);
        CREATE TABLE dst (id BIGINT PRIMARY KEY, val BIGINT NOT NULL);
    ";
    let src = r#"
import schema::users;
import schema::quotas;

query tag_user(a: int, b: text) {
    users.filter(\u -> u.id == a).map(\u -> { u.id, tag: b })
}

query tag_and_shift(where_id: int, sel_text: text, sel_int: int) {
    users.filter(\u -> u.id == where_id).map(\u -> { label: sel_text, shifted: u.val + sel_int })
}

query group_totals(min_v: int, bonus: int, min_total: int) {
    // Use `max` (returns `BIGINT`) rather than `sum` to isolate parameter ordering from MySQL 8.4's
    // pre-existing `DECIMAL` promotion on `SUM(BIGINT) + ?`.
    users
        .filter(\u -> u.val >= min_v)
        .group_by(:grp, \u -> { grp: u.grp, peak: (max(u.val) ?? 0) + bonus })
        .filter(\g -> g.peak >= min_total)
        .sort(:grp asc)
}

query join_scores(min_v: int, l_add: int, max_q: int, r_add: int, on_gap: int, sel_mul: int) {
    let l = users.filter(\u -> u.val >= min_v).map(\u -> { grp: u.grp, v: u.val + l_add });
    let r = quotas.filter(\q -> q.quota <= max_q).map(\q -> { grp: q.grp, qv: q.quota + r_add });
    l.inner_join(
        r,
        \(x, y) -> x.grp == y.grp && x.v >= y.qv + on_gap,
        \(x, y) -> { grp: x.grp, score: (x.v - y.qv) * sel_mul },
    ).sort(:grp asc, :score asc)
}

query win_lag(min_v: int, def_v: int, add_v: int) {
    users
        .filter(\u -> u.val >= min_v)
        .window(sort(:id asc), \u -> { id: u.id, prev: lag(u.val + add_v, 1, def_v) })
        .sort(:id asc)
}

query literal_collision(a: int, b: text) {
    users.filter(\u -> u.id == a).map(\u -> {
        id: u.id,
        tag: b,
        lit1: "\\'",
        lit2: "''",
        lit3: "?",
        lit4: "/* ? */ -- ?",
    })
}

suite s {
    db d {
        users {
            { id: 1, grp: 1, val: 10, name: "a" },
            { id: 2, grp: 1, val: 20, name: "b" },
            { id: 3, grp: 2, val: 5, name: "c" },
            { id: 4, grp: 2, val: 35, name: "d" },
        }
        quotas {
            { grp: 1, quota: 12 },
            { grp: 2, quota: 25 },
        }
    }

    test map_tag_user() using d {
        assert_eq(tag_user(2, "second"), [{ id: 2, tag: "second" }]);
    }
    test map_tag_and_shift() using d {
        assert_eq(tag_and_shift(1, "tag", 100), [{ label: "tag", shifted: 110 }]);
    }
    test group_by_totals() using d {
        assert_eq(group_totals(10, 7, 40), [{ grp: 2, peak: 42 }]);
        assert_eq(group_totals(5, 3, 20), [{ grp: 1, peak: 23 }, { grp: 2, peak: 38 }]);
    }
    test inner_join_scores() using d {
        assert_eq(join_scores(10, 2, 30, 1, 5, 3), [{ grp: 1, score: 27 }, { grp: 2, score: 33 }]);
    }
    test window_lag_default() using d {
        assert_eq(win_lag(10, -9, 100), [
            { id: 1, prev: -9 },
            { id: 2, prev: 110 },
            { id: 4, prev: 120 },
        ]);
    }
    test literal_collision_preserved() using d {
        assert_eq(literal_collision(2, "ok"), [{
            id: 2,
            tag: "ok",
            lit1: "\\'",
            lit2: "''",
            lit3: "?",
            lit4: "/* ? */ -- ?",
        }]);
    }
}
"#;
    assert_suite_passes_on(&Backend::ALL, ddl, src);

    let insert_rel_src = r#"
import schema::users;
import schema::dst;

query all_dst() { dst.sort(:id asc).map(\r -> { r.id, r.val }) }

modify copy_upsert(min_v: int, add_v: int, bump: int) {
    let src = users.filter(\u -> u.val >= min_v).map(\u -> { id: u.id, val: u.val + add_v });
    dst.insert(src).on_conflict(\(e, x) -> e { val: e.val + x.val + bump })
}

suite s {
    db d {
        users {
            { id: 1, grp: 1, val: 10, name: "a" },
            { id: 2, grp: 1, val: 20, name: "b" },
            { id: 4, grp: 2, val: 35, name: "d" },
        }
        dst {
            { id: 2, val: 100 },
        }
    }

    test insert_rel_on_conflict_param_order() using d {
        let _ = copy_upsert(20, 5, 11);
        assert_eq(all_dst(), [{ id: 2, val: 136 }, { id: 4, val: 40 }]);
    }
}
"#;
    assert_suite_passes_on(&[Backend::Mariadb, Backend::Mysql], ddl, insert_rel_src);
}

#[test]
fn pg_bare_scalar_params_in_select_and_where() {
    let ddl = "
        CREATE TABLE users (
            id BIGINT PRIMARY KEY,
            flag BOOLEAN NOT NULL,
            score DOUBLE PRECISION NOT NULL,
            raw BYTEA NOT NULL,
            label TEXT NOT NULL,
            small INT NOT NULL
        );
    ";
    let src = r#"
import schema::users;

query project_bare_matching(id: int, n: int, b: bool, f: float8, raw: bytea, s: text) {
    users
        .filter(\u -> u.id == id && u.flag == b && u.score == f && u.raw == raw && u.label == s && u.small == id)
        .map(\u -> { u.id, n, b, f, raw, s })
}

query project_bare_distinct(
    id: int,
    n: int,
    b: bool,
    f: float8,
    raw: bytea,
    s: text,
    opt_i: Maybe<int>,
    opt_s: Maybe<text>,
) {
    users
        .filter(\u -> u.id == id)
        .map(\u -> { u.id, x: n, flag: b, ratio: f, data: raw, note: s, opt_i, opt_s })
}

suite s {
    db d {
        users {
            { id: 1, flag: true, score: 1.5, raw: cast("hi", bytea), label: "one", small: 1 },
        }
    }

    test bare_scalars_in_select_and_where() using d {
        assert_eq(
            project_bare_matching(1, 42, true, 1.5, cast("hi", bytea), "one"),
            [{ id: 1, n: 42, b: true, f: 1.5, raw: cast("hi", bytea), s: "one" }],
        );
        assert_eq(
            project_bare_distinct(1, 0, false, -3.5, cast("", bytea), "alt", unknown, "maybe"),
            [{
                id: 1,
                x: 0,
                flag: false,
                ratio: -3.5,
                data: cast("", bytea),
                note: "alt",
                opt_i: unknown,
                opt_s: "maybe",
            }],
        );
    }
}
"#;
    assert_suite_passes_on(&[Backend::Postgres], ddl, src);
}

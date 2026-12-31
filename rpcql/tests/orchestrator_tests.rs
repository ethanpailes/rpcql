use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn rpcql_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql"))
}

fn ensure_sibling_tools() {
    let rpcql = rpcql_bin();
    let dir = rpcql.parent().unwrap();
    for tool in ["rpcqlc", "rpcql-gen"] {
        let bin = dir.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
        assert!(
            bin.exists(),
            "expected `{}` to exist next to `rpcql`; run `cargo build -p rpcqlc -p rpcql-gen` first",
            bin.display()
        );
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_orch_int_{name}_{}_{n}",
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

fn run_rpcql(cwd: &Path, args: &[&str]) -> Output {
    Command::new(rpcql_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to execute rpcql")
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

const PG_SCHEMA: &str = "\
CREATE TABLE users (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL
);

CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    user_id UUID NOT NULL,
    total_cents BIGINT NOT NULL
);
";

const PG_USERS_QUERY: &str = "\
import schema::users;

query list_users() {
    users.map(\\(u) -> { id: u.id, name: u.name })
}
";

const PG_ORDERS_QUERY: &str = "\
import schema::orders;

query list_orders(uid: uuid) {
    orders
        .filter(\\(o) -> o.user_id == uid)
        .map(\\(o) -> { id: o.id, total_cents: o.total_cents })
}
";

const SQLITE_SCHEMA: &str = "\
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL
);
";

const SQLITE_USERS_QUERY: &str = "\
import schema::users;

query all_users() {
    users.map(\\(u) -> { id: u.id, name: u.name })
}
";

#[test]
fn init_creates_project_and_refuses_overwrite() {
    let dir = TempDir::new("init");

    let out = run_rpcql(dir.path(), &["init"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
    assert!(cfg.contains("dialect = \"postgres\""), "{cfg}");
    assert!(cfg.contains("schema = \"schema.sql\""), "{cfg}");
    assert!(cfg.contains("queries = \"rpcql/queries\""), "{cfg}");
    assert!(cfg.contains("versioned = true"), "{cfg}");
    assert!(dir.path().join("rpcql/queries").is_dir());

    let second = run_rpcql(dir.path(), &["init"]);
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already exists"));

    let sqlite_dir = dir.path().join("sqlite_proj");
    let out = run_rpcql(
        dir.path(),
        &[
            "init",
            sqlite_dir.to_str().unwrap(),
            "--dialect",
            "sqlite",
            "--schema",
            "db/schema.sql",
            "--driver",
            "rusqlite",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let scfg = fs::read_to_string(sqlite_dir.join("rpcql.toml")).unwrap();
    assert!(scfg.contains("dialect = \"sqlite\""), "{scfg}");
    assert!(scfg.contains("schema = \"db/schema.sql\""), "{scfg}");
    assert!(scfg.contains("driver = \"rusqlite\""), "{scfg}");
    assert!(!scfg.contains("[postgres]"), "{scfg}");
}

#[test]
fn gen_postgres_versioned_type_overrides_subdir_and_stale_cleanup() {
    ensure_sibling_tools();
    let dir = TempDir::new("pg_gen");

    write_file(
        &dir.path().join("rpcql.toml"),
        "\
dialect = \"postgres\"
schema = \"schema.sql\"
queries = \"rpcql/queries\"

[postgres]
sql_out = \"rpcql/sql\"
versioned = true

[codegen]
lang = \"rust\"

[codegen.rust.postgres.types]
uuid = \"crate::CustomUuid\"
",
    );
    write_file(&dir.path().join("schema.sql"), PG_SCHEMA);
    write_file(&dir.path().join("rpcql/queries/users.rpcql"), PG_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries/orders.rpcql"), PG_ORDERS_QUERY);

    let nested = dir.path().join("app/sub");
    fs::create_dir_all(&nested).unwrap();

    // Also run with empty PATH to prove sibling discovery next to `rpcql` works.
    let out = Command::new(rpcql_bin())
        .current_dir(&nested)
        .env("PATH", "")
        .arg("gen")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let users_rs = fs::read_to_string(dir.path().join("src/rpcql/users.rs")).unwrap();
    assert!(users_rs.starts_with("// @generated by rpcql-gen"));
    assert!(users_rs.contains("crate::CustomUuid"), "{users_rs}");
    assert!(dir.path().join("src/rpcql/orders.rs").is_file());

    let mod_rs = fs::read_to_string(dir.path().join("src/rpcql/mod.rs")).unwrap();
    assert_eq!(
        mod_rs,
        "// @generated by rpcql. Do not edit by hand.\n\npub mod orders;\npub mod users;\n"
    );

    let users_sql = fs::read_to_string(dir.path().join("rpcql/sql/users.sql")).unwrap();
    assert!(users_sql.starts_with("-- Generated by rpcqlc"));
    assert!(
        users_sql.contains("CREATE SCHEMA IF NOT EXISTS \"rpcql_")
            || users_sql.contains("CREATE SCHEMA IF NOT EXISTS rpcql_"),
        "{users_sql}"
    );
    assert!(dir.path().join("rpcql/sql/orders.sql").is_file());

    // Second run should be a no-op with 5 unchanged files.
    let out2 = run_rpcql(&nested, &["gen"]);
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("0 written, 5 unchanged, 0 removed"),
        "{stdout2}"
    );

    // `--check` passes when up to date.
    let chk = run_rpcql(&nested, &["gen", "--check"]);
    assert!(
        chk.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // Add hand-written files and delete `orders.rpcql`.
    write_file(&dir.path().join("src/rpcql/helpers.rs"), "// hand-written\n");
    write_file(&dir.path().join("rpcql/sql/manual.sql"), "-- hand-written\n");
    fs::remove_file(dir.path().join("rpcql/queries/orders.rpcql")).unwrap();

    // `--check` reports stale and out-of-date files without deleting them.
    let chk_fail = run_rpcql(&nested, &["gen", "--check"]);
    assert!(!chk_fail.status.success());
    let err = String::from_utf8_lossy(&chk_fail.stderr);
    assert!(err.contains("stale: src/rpcql/orders.rs"), "{err}");
    assert!(err.contains("stale: rpcql/sql/orders.sql"), "{err}");
    assert!(err.contains("out of date: src/rpcql/mod.rs"), "{err}");
    assert!(dir.path().join("src/rpcql/orders.rs").exists());

    // Re-running `gen` cleans stale generated files and preserves hand-written ones.
    let out3 = run_rpcql(&nested, &["gen"]);
    assert!(
        out3.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    assert!(!dir.path().join("src/rpcql/orders.rs").exists());
    assert!(!dir.path().join("rpcql/sql/orders.sql").exists());
    assert!(dir.path().join("src/rpcql/helpers.rs").exists());
    assert!(dir.path().join("rpcql/sql/manual.sql").exists());
    let mod_rs = fs::read_to_string(dir.path().join("src/rpcql/mod.rs")).unwrap();
    assert_eq!(
        mod_rs,
        "// @generated by rpcql. Do not edit by hand.\n\npub mod users;\n"
    );
}

#[test]
fn gen_postgres_unversioned_uses_rpcql_schema() {
    ensure_sibling_tools();
    let dir = TempDir::new("pg_unversioned");

    write_file(
        &dir.path().join("rpcql.toml"),
        "\
dialect = \"postgres\"

[postgres]
versioned = false
",
    );
    write_file(&dir.path().join("schema.sql"), PG_SCHEMA);
    write_file(&dir.path().join("rpcql/queries/users.rpcql"), PG_USERS_QUERY);

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sql = fs::read_to_string(dir.path().join("rpcql/sql/users.sql")).unwrap();
    assert!(sql.contains("rpcql.\"list_users\""), "{sql}");
    assert!(!sql.contains("rpcql_"), "{sql}");
}

#[test]
fn gen_sqlite_default_and_custom_out_dir() {
    ensure_sibling_tools();
    let dir = TempDir::new("sqlite_gen");

    write_file(
        &dir.path().join("rpcql.toml"),
        "\
dialect = \"sqlite\"
schema = \"schema.sql\"

[codegen]
lang = \"rust\"
out = \"gen/db\"
",
    );
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/users.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.path().join("gen/db/users.rs").is_file());
    assert!(dir.path().join("gen/db/mod.rs").is_file());
    assert!(!dir.path().join("src/rpcql").exists());
    assert!(!dir.path().join("rpcql/sql").exists());
}

#[test]
fn gen_refuses_to_overwrite_handwritten_file() {
    ensure_sibling_tools();
    let dir = TempDir::new("no_clobber");

    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/users.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(&dir.path().join("src/rpcql/users.rs"), "// my code\n");

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refusing to overwrite non-generated file"), "{err}");
    assert_eq!(
        fs::read_to_string(dir.path().join("src/rpcql/users.rs")).unwrap(),
        "// my code\n"
    );
}

#[test]
fn gen_stages_output_so_compile_error_leaves_workspace_untouched() {
    ensure_sibling_tools();
    let dir = TempDir::new("atomic_gen");

    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/a_users.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries/b_broken.rpcql"),
        "import schema::does_not_exist;\nquery nope() { does_not_exist.map(\\(r) -> { x: r.x }) }\n",
    );
    write_file(
        &dir.path().join("src/rpcql/old.rs"),
        "// @generated by rpcql-gen (stale)\n",
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(!out.status.success());
    assert!(!dir.path().join("src/rpcql/a_users.rs").exists());
    assert!(dir.path().join("src/rpcql/old.rs").exists());
}

#[test]
fn check_succeeds_without_writing_and_reports_errors() {
    ensure_sibling_tools();
    let dir = TempDir::new("check");

    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/users.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["check"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.path().join("src").exists());

    write_file(
        &dir.path().join("rpcql/queries/bad1.rpcql"),
        "import schema::missing1;\nquery q() { missing1.map(\\(r) -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries/bad2.rpcql"),
        "import schema::missing2;\nquery q() { missing2.map(\\(r) -> { id: r.id }) }\n",
    );

    let fail = run_rpcql(dir.path(), &["check"]);
    assert!(!fail.status.success());
    let err = String::from_utf8_lossy(&fail.stderr);
    assert!(err.contains("bad1.rpcql"), "{err}");
    assert!(err.contains("bad2.rpcql"), "{err}");
}

#[test]
fn gen_rejects_mod_rpcql_and_invalid_rust_ident() {
    ensure_sibling_tools();
    let dir = TempDir::new("bad_names");

    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(&dir.path().join("rpcql/queries/mod.rpcql"), SQLITE_USERS_QUERY);

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("collides with generated `mod.rs`"));

    fs::remove_file(dir.path().join("rpcql/queries/mod.rpcql")).unwrap();
    write_file(
        &dir.path().join("rpcql/queries/bad-name.rpcql"),
        SQLITE_USERS_QUERY,
    );
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(!out2.status.success());
    assert!(
        String::from_utf8_lossy(&out2.stderr).contains("not a valid Rust module identifier")
    );
}

#[test]
fn gen_go_uses_subpackages_and_removes_empty_stale_dirs() {
    ensure_sibling_tools();
    let dir = TempDir::new("go_gen");

    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\n\n[codegen]\nlang = \"go\"\n",
    );
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/users.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let users_go = fs::read_to_string(dir.path().join("internal/rpcql/users/users.go")).unwrap();
    assert!(users_go.starts_with("// Code generated by rpcql-gen"));
    assert!(users_go.contains("package users"));
    assert!(dir.path().join("internal/rpcql/extra/extra.go").is_file());
    assert!(!dir.path().join("internal/rpcql/mod.rs").exists());

    // Delete `extra.rpcql`; `extra/extra.go` and the now-empty `extra/` dir should be removed.
    fs::remove_file(dir.path().join("rpcql/queries/extra.rpcql")).unwrap();
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(out2.status.success());
    assert!(!dir.path().join("internal/rpcql/extra").exists());
    assert!(dir.path().join("internal/rpcql/users/users.go").is_file());
}

#[test]
fn gen_python_writes_package_with_init_and_cleans_stale_files() {
    ensure_sibling_tools();
    let dir = TempDir::new("py_gen");

    let init_out = run_rpcql(dir.path(), &["init", "--dialect", "sqlite", "--lang", "python"]);
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
    assert!(cfg.contains("lang = \"python\""));
    assert!(cfg.contains("# out = \"src/rpcql\""));

    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/users.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let users_py = fs::read_to_string(dir.path().join("src/rpcql/users.py")).unwrap();
    assert!(users_py.starts_with("# @generated by rpcql-gen"));
    assert!(users_py.contains("class UsersClient:"));
    let init_py = fs::read_to_string(dir.path().join("src/rpcql/__init__.py")).unwrap();
    assert!(init_py.starts_with("# @generated by rpcql."));
    assert!(init_py.contains("from . import extra"));
    assert!(init_py.contains("from . import users"));
    assert!(dir.path().join("src/rpcql/extra.py").is_file());
    assert!(!dir.path().join("src/rpcql/mod.rs").exists());

    let check_out = run_rpcql(dir.path(), &["gen", "--check"]);
    assert!(check_out.status.success());

    // Delete `extra.rpcql`; `extra.py` should be removed and `__init__.py` updated.
    fs::remove_file(dir.path().join("rpcql/queries/extra.rpcql")).unwrap();
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(out2.status.success());
    assert!(!dir.path().join("src/rpcql/extra.py").exists());
    let init_py2 = fs::read_to_string(dir.path().join("src/rpcql/__init__.py")).unwrap();
    assert!(!init_py2.contains("extra"));
    assert!(init_py2.contains("from . import users"));

    // Reject `__init__.rpcql` collision.
    write_file(
        &dir.path().join("rpcql/queries/__init__.rpcql"),
        SQLITE_USERS_QUERY,
    );
    let bad = run_rpcql(dir.path(), &["gen"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("collides with generated `__init__.py`"));
}

#[test]
fn gen_java_writes_pascal_case_clients_and_detects_collisions() {
    ensure_sibling_tools();
    let dir = TempDir::new("java_gen");

    let init_out = run_rpcql(dir.path(), &["init", "--dialect", "sqlite", "--lang", "java"]);
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
    assert!(cfg.contains("lang = \"java\""));
    assert!(cfg.contains("# out = \"src/main/java/rpcql\""));

    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/user_accounts.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let users_java =
        fs::read_to_string(dir.path().join("src/main/java/rpcql/UserAccountsClient.java")).unwrap();
    assert!(users_java.starts_with("// @generated by rpcql-gen"));
    assert!(users_java.contains("public final class UserAccountsClient"));
    assert!(dir.path().join("src/main/java/rpcql/ExtraClient.java").is_file());

    let check_out = run_rpcql(dir.path(), &["gen", "--check"]);
    assert!(check_out.status.success());

    fs::remove_file(dir.path().join("rpcql/queries/extra.rpcql")).unwrap();
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(out2.status.success());
    assert!(!dir.path().join("src/main/java/rpcql/ExtraClient.java").exists());
    assert!(dir.path().join("src/main/java/rpcql/UserAccountsClient.java").is_file());

    // PascalCase collision between `user_accounts.rpcql` and `userAccounts.rpcql`.
    write_file(
        &dir.path().join("rpcql/queries/userAccounts.rpcql"),
        SQLITE_USERS_QUERY,
    );
    let bad = run_rpcql(dir.path(), &["gen"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("UserAccountsClient.java"));
}

#[test]
fn gen_kotlin_writes_pascal_case_clients_and_cleans_stale_files() {
    ensure_sibling_tools();
    let dir = TempDir::new("kotlin_gen");

    let init_out = run_rpcql(dir.path(), &["init", "--dialect", "sqlite", "--lang", "kotlin"]);
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
    assert!(cfg.contains("lang = \"kotlin\""));
    assert!(cfg.contains("# out = \"src/main/kotlin/rpcql\""));

    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(
        &dir.path().join("rpcql/queries/user_accounts.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let users_kt =
        fs::read_to_string(dir.path().join("src/main/kotlin/rpcql/UserAccountsClient.kt")).unwrap();
    assert!(users_kt.starts_with("// @generated by rpcql-gen"));
    assert!(users_kt.contains("class UserAccountsClient"));
    assert!(dir.path().join("src/main/kotlin/rpcql/ExtraClient.kt").is_file());

    assert!(run_rpcql(dir.path(), &["gen", "--check"]).status.success());

    fs::remove_file(dir.path().join("rpcql/queries/extra.rpcql")).unwrap();
    assert!(run_rpcql(dir.path(), &["gen"]).status.success());
    assert!(!dir.path().join("src/main/kotlin/rpcql/ExtraClient.kt").exists());
    assert!(dir.path().join("src/main/kotlin/rpcql/UserAccountsClient.kt").is_file());
}

#[test]
fn gen_typescript_writes_modules_and_index_and_cleans_stale_files() {
    ensure_sibling_tools();
    let dir = TempDir::new("ts_gen");

    let init_out = run_rpcql(dir.path(), &["init", "--dialect", "sqlite", "--lang", "typescript"]);
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
    assert!(cfg.contains("lang = \"typescript\""));
    assert!(cfg.contains("# out = \"src/rpcql\""));

    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(&dir.path().join("rpcql/queries/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries/extra.rpcql"), SQLITE_USERS_QUERY);

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let users_ts = fs::read_to_string(dir.path().join("src/rpcql/users.ts")).unwrap();
    assert!(users_ts.starts_with("// @generated by rpcql-gen"));
    assert!(users_ts.contains("export class UsersClient"));
    let index_ts = fs::read_to_string(dir.path().join("src/rpcql/index.ts")).unwrap();
    assert!(index_ts.contains("export * as users from \"./users.ts\";"));
    assert!(index_ts.contains("export * as extra from \"./extra.ts\";"));

    assert!(run_rpcql(dir.path(), &["gen", "--check"]).status.success());

    fs::remove_file(dir.path().join("rpcql/queries/extra.rpcql")).unwrap();
    assert!(run_rpcql(dir.path(), &["gen"]).status.success());
    assert!(!dir.path().join("src/rpcql/extra.ts").exists());
    let index_ts2 = fs::read_to_string(dir.path().join("src/rpcql/index.ts")).unwrap();
    assert!(!index_ts2.contains("extra"));
    assert!(index_ts2.contains("export * as users from \"./users.ts\";"));

    write_file(&dir.path().join("rpcql/queries/index.rpcql"), SQLITE_USERS_QUERY);
    let bad = run_rpcql(dir.path(), &["gen"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("collides with generated `index.ts`"));
}

#[test]
fn init_and_gen_mysql_projects() {
    ensure_sibling_tools();
    let schema = "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(255) NOT NULL);\n";
    let query = "import schema::users;\nquery all_users() { users.map(\\(u) -> { id: u.id, name: u.name }) }\n";

    let cases = [
        ("rust", "# driver = \"rpcql-mysql\"", "src/rpcql/users.rs"),
        ("go", "# driver = \"database-sql\"", "internal/rpcql/users/users.go"),
        ("python", "# driver = \"dbapi\"", "src/rpcql/users.py"),
        ("java", "# driver = \"jdbc\"", "src/main/java/rpcql/UsersClient.java"),
        ("kotlin", "# driver = \"jdbc\"", "src/main/kotlin/rpcql/UsersClient.kt"),
        ("typescript", "# driver = \"mysql2\"", "src/rpcql/users.ts"),
    ];

    for (lang, driver_comment, expected_file) in cases {
        let dir = TempDir::new(&format!("mysql_{lang}"));
        let init_out = run_rpcql(dir.path(), &["init", "--dialect", "mysql", "--lang", lang]);
        assert!(
            init_out.status.success(),
            "{lang} init stderr: {}",
            String::from_utf8_lossy(&init_out.stderr)
        );
        let cfg = fs::read_to_string(dir.path().join("rpcql.toml")).unwrap();
        assert!(cfg.contains("dialect = \"mysql\""));
        assert!(cfg.contains(driver_comment), "{lang} cfg:\n{cfg}");

        write_file(&dir.path().join("schema.sql"), schema);
        write_file(&dir.path().join("rpcql/queries/users.rpcql"), query);

        let gen_out = run_rpcql(dir.path(), &["gen"]);
        assert!(
            gen_out.status.success(),
            "{lang} gen stderr: {}",
            String::from_utf8_lossy(&gen_out.stderr)
        );
        assert!(dir.path().join(expected_file).is_file(), "{lang} missing {expected_file}");
        let check_out = run_rpcql(dir.path(), &["gen", "--check"]);
        assert!(
            check_out.status.success(),
            "{lang} check stderr: {}",
            String::from_utf8_lossy(&check_out.stderr)
        );
    }
}

#[test]
fn config_library_discovers_project_from_nested_file_or_dir() {
    let dir = TempDir::new("config_from");
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"postgres\"\nschema = \"db/schema.sql\"\n",
    );
    let nested_file = dir.path().join("rpcql/queries/sub/users.rpcql");
    write_file(&nested_file, "");

    let found_from_file = rpcql::config::discover_config_from(&nested_file).unwrap();
    let found_from_dir = rpcql::config::discover_config_from(nested_file.parent().unwrap()).unwrap();
    assert_eq!(found_from_file, dir.path().join("rpcql.toml"));
    assert_eq!(found_from_dir, dir.path().join("rpcql.toml"));

    let loaded = rpcql::config::load_project_from(&nested_file).unwrap();
    assert_eq!(loaded.root, dir.path());
    assert_eq!(loaded.config.dialect, rpcql::config::Dialect::Postgres);
    assert_eq!(loaded.resolve(&loaded.config.schema), dir.path().join("db/schema.sql"));
}

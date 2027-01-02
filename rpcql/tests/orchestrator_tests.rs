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
    assert!(cfg.contains("entry = \"rpcql/queries.rpcql\""), "{cfg}");
    assert!(cfg.contains("versioned = true"), "{cfg}");
    assert!(dir.path().join("rpcql/queries.rpcql").is_file());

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
entry = \"rpcql/queries.rpcql\"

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
    write_file(&dir.path().join("rpcql/users.rpcql"), PG_USERS_QUERY);
    write_file(&dir.path().join("rpcql/orders.rpcql"), PG_ORDERS_QUERY);
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import users;\nimport orders;\n",
    );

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
    assert!(mod_rs.starts_with("// @generated by rpcql-gen"), "{mod_rs}");
    assert!(mod_rs.contains("pub mod orders;"), "{mod_rs}");
    assert!(mod_rs.contains("pub mod users;"), "{mod_rs}");

    let queries_sql = fs::read_to_string(dir.path().join("rpcql/sql/queries.sql")).unwrap();
    assert!(queries_sql.starts_with("-- Generated by rpcqlc"));
    assert!(
        queries_sql.contains("CREATE SCHEMA IF NOT EXISTS \"rpcql_")
            || queries_sql.contains("CREATE SCHEMA IF NOT EXISTS rpcql_"),
        "{queries_sql}"
    );
    assert!(queries_sql.contains("users__list_users"), "{queries_sql}");
    assert!(queries_sql.contains("orders__list_orders"), "{queries_sql}");

    // Second run should be a no-op with 4 unchanged files (users.rs, orders.rs, mod.rs, queries.sql).
    let out2 = run_rpcql(&nested, &["gen"]);
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("0 written, 4 unchanged, 0 removed"),
        "{stdout2}"
    );

    // `--check` passes when up to date.
    let chk = run_rpcql(&nested, &["gen", "--check"]);
    assert!(
        chk.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // Add hand-written files and drop `orders` from `queries.rpcql`.
    write_file(&dir.path().join("src/rpcql/helpers.rs"), "// hand-written\n");
    write_file(&dir.path().join("rpcql/sql/manual.sql"), "-- hand-written\n");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");

    // `--check` reports stale and out-of-date files without deleting them.
    let chk_fail = run_rpcql(&nested, &["gen", "--check"]);
    assert!(!chk_fail.status.success());
    let err = String::from_utf8_lossy(&chk_fail.stderr);
    assert!(err.contains("stale: src/rpcql/orders.rs"), "{err}");
    assert!(err.contains("out of date: rpcql/sql/queries.sql"), "{err}");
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
    assert!(dir.path().join("src/rpcql/helpers.rs").exists());
    assert!(dir.path().join("rpcql/sql/manual.sql").exists());
    let mod_rs = fs::read_to_string(dir.path().join("src/rpcql/mod.rs")).unwrap();
    assert!(!mod_rs.contains("pub mod orders;"), "{mod_rs}");
    assert!(mod_rs.contains("pub mod users;"), "{mod_rs}");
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
    write_file(&dir.path().join("rpcql/queries.rpcql"), PG_USERS_QUERY);

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sql = fs::read_to_string(dir.path().join("rpcql/sql/queries.sql")).unwrap();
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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");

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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");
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
        &dir.path().join("rpcql/a_users.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/b_broken.rpcql"),
        "import schema::does_not_exist;\nquery nope() { does_not_exist.map(\\(r) -> { x: r.x }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import a_users;\nimport b_broken;\n",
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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");

    let out = run_rpcql(dir.path(), &["check"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.path().join("src").exists());

    write_file(
        &dir.path().join("rpcql/bad1.rpcql"),
        "import schema::missing1;\nquery q() { missing1.map(\\(r) -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/bad2.rpcql"),
        "import schema::missing2;\nquery q() { missing2.map(\\(r) -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import users;\nimport bad1;\nimport bad2;\n",
    );

    let fail = run_rpcql(dir.path(), &["check"]);
    assert!(!fail.status.success());
    let err = String::from_utf8_lossy(&fail.stderr);
    assert!(err.contains("bad1.rpcql"), "{err}");
    assert!(err.contains("bad2.rpcql"), "{err}");
}

#[test]
fn gen_rejects_schema_rpcql_and_circular_imports() {
    ensure_sibling_tools();
    let dir = TempDir::new("bad_names");

    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), SQLITE_SCHEMA);
    write_file(&dir.path().join("rpcql/schema.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let out = run_rpcql(dir.path(), &["gen"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("reserved"));

    fs::remove_file(dir.path().join("rpcql/schema.rpcql")).unwrap();
    write_file(&dir.path().join("rpcql/a.rpcql"), "import b;\nfn fa() -> int { 1 }\n");
    write_file(&dir.path().join("rpcql/b.rpcql"), "import a;\nfn fb() -> int { 2 }\n");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import a;\n");
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("circular"));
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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/extra.rpcql"), SQLITE_USERS_QUERY);
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import users;\nimport extra;\n",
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

    // Drop `extra` from `queries.rpcql`; `extra/extra.go` and the now-empty `extra/` dir should be removed.
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");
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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/extra.rpcql"), SQLITE_USERS_QUERY);
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import users;\nimport extra;\n",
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
    assert!(init_py.starts_with("# @generated by rpcql-gen"));
    assert!(init_py.contains("from . import extra"));
    assert!(init_py.contains("from . import users"));
    assert!(dir.path().join("src/rpcql/extra.py").is_file());
    assert!(dir.path().join("src/rpcql/_rpcql_module.py").is_file());
    assert!(!dir.path().join("src/rpcql/mod.rs").exists());

    let check_out = run_rpcql(dir.path(), &["gen", "--check"]);
    assert!(check_out.status.success());

    // Drop `extra` from `queries.rpcql`; `extra.py` should be removed and `__init__.py` updated.
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(out2.status.success());
    assert!(!dir.path().join("src/rpcql/extra.py").exists());
    let init_py2 = fs::read_to_string(dir.path().join("src/rpcql/__init__.py")).unwrap();
    assert!(!init_py2.contains("extra"));
    assert!(init_py2.contains("from . import users"));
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
        &dir.path().join("rpcql/user_accounts.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import user_accounts;\nimport extra;\n",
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

    write_file(&dir.path().join("rpcql/queries.rpcql"), "import user_accounts;\n");
    let out2 = run_rpcql(dir.path(), &["gen"]);
    assert!(out2.status.success());
    assert!(!dir.path().join("src/main/java/rpcql/ExtraClient.java").exists());
    assert!(dir.path().join("src/main/java/rpcql/UserAccountsClient.java").is_file());
    assert!(dir.path().join("src/main/java/rpcql/RpcqlModule.java").is_file());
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
        &dir.path().join("rpcql/user_accounts.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/extra.rpcql"),
        SQLITE_USERS_QUERY,
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import user_accounts;\nimport extra;\n",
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

    write_file(&dir.path().join("rpcql/queries.rpcql"), "import user_accounts;\n");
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
    write_file(&dir.path().join("rpcql/users.rpcql"), SQLITE_USERS_QUERY);
    write_file(&dir.path().join("rpcql/extra.rpcql"), SQLITE_USERS_QUERY);
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import users;\nimport extra;\n",
    );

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

    write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");
    assert!(run_rpcql(dir.path(), &["gen"]).status.success());
    assert!(!dir.path().join("src/rpcql/extra.ts").exists());
    let index_ts2 = fs::read_to_string(dir.path().join("src/rpcql/index.ts")).unwrap();
    assert!(!index_ts2.contains("extra"));
    assert!(index_ts2.contains("export * as users from \"./users.ts\";"));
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
        write_file(&dir.path().join("rpcql/users.rpcql"), query);
        write_file(&dir.path().join("rpcql/queries.rpcql"), "import users;\n");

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
    assert_eq!(loaded.config.dialect, "postgres");
    assert_eq!(loaded.resolve(&loaded.config.schema), dir.path().join("db/schema.sql"));
}

#[test]
fn rpcql_test_runs_sqlite_suites_including_standalone_test_file() {
    ensure_sibling_tools();
    let dir = TempDir::new("run_tests");
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    write_file(
        &dir.path().join("rpcql/inventory.rpcql"),
        "query list_items() { schema::items.sort(:id asc).map(\\i -> { id: i.id, name: i.name }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import inventory::list_items;\n",
    );
    write_file(
        &dir.path().join("rpcql/items_test.rpcql"),
        r#"
import inventory::list_items;
suite items_suite {
    db seed {
        items { { id: 1, name: "bolt" }, { id: 2, name: "nut" } }
    }
    test lists_all() using seed {
        assert_eq(list_items(), [{ id: 1, name: "bolt" }, { id: 2, name: "nut" }]);
    }
}
"#,
    );

    let out = Command::new(rpcql_bin())
        .current_dir(dir.path())
        .args(["test"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("1 passed; 0 failed"), "stdout:\n{stdout}");
}

#[test]
fn rpcql_explain_handles_sqlite_sql_only_named_args_composite_and_noop_modify() {
    ensure_sibling_tools();
    let dir = TempDir::new("explain");
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    write_file(
        &dir.path().join("rpcql/inventory.rpcql"),
        r#"
struct Overview {
    all: rel { id: int, name: text },
    first_item: First<{ id: int }>,
}

query get_item(item_id: int) {
    schema::items
        .filter(\row -> row.id == item_id)
        .map(\row -> { id: row.id, name: row.name })
        .first()
}

query overview() -> Overview {
    Overview {
        all: schema::items.sort(:id asc).map(\row -> { id: row.id, name: row.name }),
        first_item: schema::items.sort(:id asc).map(\row -> { id: row.id }).first(),
    }
}

query label_only(flag: bool) -> text {
    if flag { "on" } else { "off" }
}

type ItemRow = { id: int, name: text };

modify rename_item(item_id: int, next_name: Maybe<text>) {
    var updater: \ItemRow -> ItemRow = \row -> row;
    if let name = next_name {
        let prev = updater;
        updater = \row -> prev(row) { name: name };
    }
    schema::items
        .filter(\row -> row.id == item_id)
        .update(updater)
}
"#,
    );
    write_file(&dir.path().join("rpcql/queries.rpcql"), "import inventory;\n");

    // Default SQLite EXPLAIN runs EXPLAIN QUERY PLAN against an in-memory DB seeded with schema.sql.
    let plan_out = run_rpcql(dir.path(), &["explain", "inventory::get_item", "--args", "[42]"]);
    let plan_stdout = String::from_utf8_lossy(&plan_out.stdout);
    let plan_stderr = String::from_utf8_lossy(&plan_out.stderr);
    assert!(plan_out.status.success(), "stdout:\n{plan_stdout}\nstderr:\n{plan_stderr}");
    assert!(plan_stdout.contains("-- query inventory::get_item (sqlite, optional)"), "{plan_stdout}");
    assert!(plan_stdout.contains("SELECT"), "{plan_stdout}");
    assert!(plan_stdout.contains("--   ?1 = 42"), "{plan_stdout}");
    assert!(plan_stdout.contains("-- explain:"), "{plan_stdout}");
    assert!(plan_stdout.contains("SEARCH items"), "{plan_stdout}");

    // `--sql-only` omits the `-- explain:` section and accepts named JSON object arguments.
    let sql_only = run_rpcql(
        dir.path(),
        &[
            "explain",
            "inventory::get_item",
            "--args",
            r#"{"item_id": 7}"#,
            "--sql-only",
        ],
    );
    let sql_stdout = String::from_utf8_lossy(&sql_only.stdout);
    assert!(sql_only.status.success(), "stderr: {}", String::from_utf8_lossy(&sql_only.stderr));
    assert!(sql_stdout.contains("--   ?1 = 7"), "{sql_stdout}");
    assert!(!sql_stdout.contains("-- explain:"), "{sql_stdout}");

    // Composite query prints both slots and their plans.
    let comp_out = run_rpcql(dir.path(), &["explain", "inventory::overview"]);
    let comp_stdout = String::from_utf8_lossy(&comp_out.stdout);
    assert!(comp_out.status.success(), "stderr: {}", String::from_utf8_lossy(&comp_out.stderr));
    assert!(comp_stdout.contains("[slot 1/2, many]"), "{comp_stdout}");
    assert!(comp_stdout.contains("[slot 2/2, optional]"), "{comp_stdout}");

    // Pure script-phase query reports no SQL statements.
    let pure_out = run_rpcql(dir.path(), &["explain", "inventory::label_only", "--args", "[true]"]);
    let pure_stdout = String::from_utf8_lossy(&pure_out.stdout);
    assert!(pure_out.status.success(), "stderr: {}", String::from_utf8_lossy(&pure_out.stderr));
    assert!(pure_stdout.contains("no SQL statements"), "{pure_stdout}");

    // Dynamic modify with zero updated columns reports a no-op; with a column it prints SQL + plan.
    let noop_out = run_rpcql(
        dir.path(),
        &["explain", "inventory::rename_item", "--args", "[1, null]"],
    );
    let noop_stdout = String::from_utf8_lossy(&noop_out.stdout);
    assert!(noop_out.status.success(), "stderr: {}", String::from_utf8_lossy(&noop_out.stderr));
    assert!(noop_stdout.contains("no-op"), "{noop_stdout}");

    let upd_out = run_rpcql(
        dir.path(),
        &["explain", "inventory::rename_item", "--args", r#"[1, "bolt"]"#],
    );
    let upd_stdout = String::from_utf8_lossy(&upd_out.stdout);
    assert!(upd_out.status.success(), "stderr: {}", String::from_utf8_lossy(&upd_out.stderr));
    assert!(upd_stdout.contains("UPDATE"), "{upd_stdout}");
    assert!(upd_stdout.contains("-- explain:"), "{upd_stdout}");

    // Unknown entry point exits non-zero and lists available entry points.
    let bad_out = run_rpcql(dir.path(), &["explain", "inventory::missing"]);
    assert!(!bad_out.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(bad_stderr.contains("inventory::get_item (query)"), "{bad_stderr}");
}

#[test]
fn external_jsonl_backend_plugin_works_for_check_capabilities_test_and_explain() {
    use std::os::unix::fs::PermissionsExt;

    ensure_sibling_tools();
    let dir = TempDir::new("ext_backend");
    let driver_path = dir.path().join("mock-backend.py");
    write_file(
        &driver_path,
        r#"#!/usr/bin/env python3
import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    req_id = req["id"]
    method = req["method"]
    params = req.get("params") or {}
    if method == "info":
        result = {
            "protocol_version": 1,
            "name": "duckmock",
            "scalar_types": [
                {"name": "bool", "numeric": False, "orderable": True, "equatable": True},
                {"name": "int", "numeric": True, "orderable": True, "equatable": True},
                {"name": "text", "numeric": False, "orderable": True, "equatable": True},
            ],
            "int_literal_type": "int",
            "float_literal_type": "int",
            "string_literal_type": "text",
            "scalar_fns": [
                {"name": "shout", "sig": {"params": [{"Scalar": "text"}], "ret": {"Scalar": "text"}}},
            ],
            "capabilities": {
                "returning": False,
                "full_outer_join": True,
                "targeted_on_conflict": True,
                "framed_ranking_windows": False,
            },
        }
    elif method == "can_cast":
        result = True
    elif method == "load_ddl":
        result = {
            "format_version": 0,
            "tables": {
                "items": {
                    "name": "items",
                    "columns": {
                        "id": {"Scalar": "int"},
                        "name": {"Scalar": "text"},
                    },
                }
            },
        }
    elif method == "run_tests":
        result = {
            "passed": 1,
            "failed": 0,
            "outcomes": [{"full_name": "items_test::s::ok", "error": None}],
        }
    elif method == "explain":
        entry = params["entry"]
        sql_only = params["sql_only"]
        result = {
            "output": f"-- {entry} (duckmock, sql_only={sql_only})\nSELECT id, shout(name) FROM items\n",
        }
    elif method == "shutdown":
        print(json.dumps({"id": req_id, "ok": True, "result": {}}), flush=True)
        break
    else:
        print(json.dumps({"id": req_id, "ok": False, "error": f"unknown method {method}"}), flush=True)
        continue
    print(json.dumps({"id": req_id, "ok": True, "result": result}), flush=True)
"#,
    );
    fs::set_permissions(&driver_path, fs::Permissions::from_mode(0o755)).unwrap();

    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"duckmock\"\nbackend = \"mock-backend.py\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    write_file(&dir.path().join("schema.sql"), "-- parsed by duckmock backend\n");
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "query list_items() { schema::items.map(\\row -> { id: row.id, name: shout(row.name) }) }\n",
    );

    let check_out = run_rpcql(dir.path(), &["check"]);
    assert!(
        check_out.status.success(),
        "check stderr:\n{}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    let test_out = run_rpcql(dir.path(), &["test"]);
    let test_stdout = String::from_utf8_lossy(&test_out.stdout);
    assert!(
        test_out.status.success(),
        "test stderr:\n{}",
        String::from_utf8_lossy(&test_out.stderr)
    );
    assert!(test_stdout.contains("1 passed; 0 failed"), "{test_stdout}");

    let explain_out = run_rpcql(dir.path(), &["explain", "list_items", "--sql-only"]);
    let explain_stdout = String::from_utf8_lossy(&explain_out.stdout);
    assert!(
        explain_out.status.success(),
        "explain stderr:\n{}",
        String::from_utf8_lossy(&explain_out.stderr)
    );
    assert!(explain_stdout.contains("duckmock, sql_only=True"), "{explain_stdout}");

    // Capabilities declared false (`returning`, `framed_ranking_windows`) fail at check time.
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        concat!(
            "modify add_item(id: int, name: text) {\n",
            "    schema::items.insert({ id: id, name: name }).returning(\\r -> { id: r.id })\n",
            "}\n",
            "query ranked() {\n",
            "    schema::items.window(sort(:id asc), rows(..=@), \\r -> { n: row_number() })\n",
            "}\n",
        ),
    );
    let bad_check = run_rpcql(dir.path(), &["check"]);
    assert!(!bad_check.status.success(), "expected capability check failure");
    let bad_stderr = String::from_utf8_lossy(&bad_check.stderr);
    assert!(bad_stderr.contains("returning"), "{bad_stderr}");
    assert!(bad_stderr.contains("window frame"), "{bad_stderr}");
}

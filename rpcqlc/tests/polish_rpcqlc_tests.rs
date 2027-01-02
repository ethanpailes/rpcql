use rpcql_core::{Catalog, CompiledModule, FORMAT_VERSION, InterfaceSchema, TableSchema, Type};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rpcqlc_polish_{label}_{}_{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, contents).unwrap();
        full
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn rpcqlc_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rpcqlc"));
    cmd.env_remove("RPCQL_DB_URL")
        .env_remove("DATABASE_URL")
        .env_remove("RPCQL_TEST_DB_URL");
    cmd
}

fn run(args: &[&str]) -> Output {
    rpcqlc_cmd().args(args).output().unwrap()
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "expected success, got {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_str(out),
        stderr_str(out)
    );
}

fn assert_err(out: &Output) {
    assert!(
        !out.status.success(),
        "expected failure, got success\nstdout:\n{}\nstderr:\n{}",
        stdout_str(out),
        stderr_str(out)
    );
}

fn simple_items_ddl(dialect: &str) -> &'static str {
    match dialect {
        "postgres" => "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT NOT NULL);\n",
        "mysql" | "mariadb" => {
            "CREATE TABLE items (id BIGINT PRIMARY KEY, name VARCHAR(255) NOT NULL);\n"
        }
        _ => "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    }
}

fn write_simple_project(dir: &TempDir, dialect: &str) -> (PathBuf, PathBuf) {
    let ddl = dir.write("schema.sql", simple_items_ddl(dialect));
    let src = dir.write(
        "queries.rpcql",
        r#"
import schema::items;

query get_item(id: int) {
    items.filter(\i -> i.id == id).map(\i -> { id: i.id, name: i.name })
}
"#,
    );
    (ddl, src)
}

fn sample_schema_json(with_pg_enum: bool) -> String {
    let mut catalog = Catalog::new();
    let mut cols = BTreeMap::new();
    cols.insert("id".to_string(), Type::int());
    cols.insert("name".to_string(), Type::scalar("text"));
    let mut items = TableSchema::new("items", cols);
    if with_pg_enum {
        items
            .columns
            .insert("status".to_string(), Type::scalar("text"));
        items
            .custom_types
            .insert("status".to_string(), "status_kind".to_string());
    }
    catalog.add_table(items);
    serde_json::to_string_pretty(&catalog).unwrap()
}

// ---------- compile CLI ----------

#[test]
fn compile_errors_when_missing_ddl_and_schema_json() {
    let dir = TempDir::new("compile_no_schema");
    let src = dir.write("q.rpcql", "query ping() -> int { 1 }\n");

    let out = run(&["compile", src.to_str().unwrap()]);
    assert_err(&out);
    let err = stderr_str(&out);
    assert!(err.contains("--ddl") && err.contains("--schema-json"), "{err}");
}

#[test]
fn compile_errors_when_both_ddl_and_schema_json_provided() {
    let dir = TempDir::new("compile_both_schema");
    let (ddl, src) = write_simple_project(&dir, "sqlite");
    let schema_json = dir.write("schema.json", &sample_schema_json(false));

    let out = run(&[
        "compile",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--schema-json",
        schema_json.to_str().unwrap(),
    ]);
    assert_err(&out);
}

#[test]
fn compile_errors_on_missing_input_files() {
    let dir = TempDir::new("compile_missing_files");
    let (ddl, src) = write_simple_project(&dir, "sqlite");
    let missing = dir.path().join("does_not_exist");

    let out_src = run(&[
        "compile",
        missing.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_err(&out_src);

    let out_ddl = run(&[
        "compile",
        src.to_str().unwrap(),
        "--ddl",
        missing.to_str().unwrap(),
    ]);
    assert_err(&out_ddl);

    let out_json = run(&[
        "compile",
        src.to_str().unwrap(),
        "--schema-json",
        missing.to_str().unwrap(),
    ]);
    assert_err(&out_json);
}

#[test]
fn compile_multiple_ddl_files_in_order() {
    let dir = TempDir::new("compile_multi_ddl");
    let ddl1 = dir.write(
        "01_init.sql",
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let ddl2 = dir.write(
        "02_alter.sql",
        r#"
ALTER TABLE authors ADD COLUMN bio TEXT;
CREATE TABLE books (
    id INTEGER PRIMARY KEY,
    author_id INTEGER NOT NULL REFERENCES authors(id),
    title TEXT NOT NULL
);
"#,
    );
    let src = dir.write(
        "queries.rpcql",
        r#"
import schema::authors;
import schema::books;

query author_books(aid: int) {
    authors
        .filter(\a -> a.id == aid)
        .inner_join(books, \(a, b) -> a.id == b.author_id, \(a, b) -> {
            author: a.name,
            bio: a.bio,
            title: b.title,
        })
}
"#,
    );
    let mod_out = dir.path().join("mod.rpcqlc");

    let out = run(&[
        "compile",
        src.to_str().unwrap(),
        "--ddl",
        ddl1.to_str().unwrap(),
        "--ddl",
        ddl2.to_str().unwrap(),
        "--module-out",
        mod_out.to_str().unwrap(),
    ]);
    assert_ok(&out);

    let module: CompiledModule =
        serde_json::from_str(&fs::read_to_string(&mod_out).unwrap()).unwrap();
    let authors = module.schema.get("authors").unwrap();
    assert!(authors.columns.contains_key("bio"));
    assert!(module.schema.get("books").is_some());
}

#[test]
fn compile_valid_schema_json_across_dialects() {
    let dir = TempDir::new("compile_schema_json");
    let schema_json = dir.write("schema.json", &sample_schema_json(false));
    let src = dir.write(
        "queries.rpcql",
        "import schema::items;\nquery all() { items.map(\\i -> { id: i.id }) }\n",
    );

    for dialect in ["sqlite", "postgres", "mysql", "mariadb"] {
        let out = run(&[
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            dialect,
            "--schema-json",
            schema_json.to_str().unwrap(),
        ]);
        assert_ok(&out);
        let iface: InterfaceSchema = serde_json::from_str(&stdout_str(&out)).unwrap();
        assert_eq!(iface.format_version, FORMAT_VERSION);
        assert_eq!(iface.dialect, dialect);
        assert_eq!(iface.queries.len(), 1);
    }
}

#[test]
fn compile_errors_on_invalid_schema_json_syntax() {
    let dir = TempDir::new("compile_bad_schema_json");
    let (_, src) = write_simple_project(&dir, "sqlite");
    let bad = dir.write("bad.json", "{ not valid json");

    let out = run(&[
        "compile",
        src.to_str().unwrap(),
        "--schema-json",
        bad.to_str().unwrap(),
    ]);
    assert_err(&out);
}

#[test]
fn compile_all_builtin_dialects() {
    for dialect in ["sqlite", "postgres", "mysql", "mariadb"] {
        let dir = TempDir::new(&format!("compile_dialect_{dialect}"));
        let (ddl, src) = write_simple_project(&dir, dialect);
        let iface_out = dir.path().join("iface.json");
        let mod_out = dir.path().join("mod.rpcqlc");

        let out = run(&[
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
            "--interface-out",
            iface_out.to_str().unwrap(),
            "--module-out",
            mod_out.to_str().unwrap(),
        ]);
        assert_ok(&out);
        let iface: InterfaceSchema =
            serde_json::from_str(&fs::read_to_string(&iface_out).unwrap()).unwrap();
        let module: CompiledModule =
            serde_json::from_str(&fs::read_to_string(&mod_out).unwrap()).unwrap();
        assert_eq!(iface.dialect, dialect);
        assert_eq!(module.dialect, dialect);
        assert_eq!(iface.format_version, FORMAT_VERSION);
        assert_eq!(module.format_version, FORMAT_VERSION);
    }
}

#[test]
fn compile_interface_defaults_to_stdout_and_file_flag_silences_stdout() {
    let dir = TempDir::new("compile_stdout");
    let (ddl, src) = write_simple_project(&dir, "sqlite");

    let to_stdout = run(&[
        "compile",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_ok(&to_stdout);
    let iface_stdout: InterfaceSchema = serde_json::from_str(&stdout_str(&to_stdout)).unwrap();
    assert_eq!(iface_stdout.queries.len(), 1);
    assert_eq!(iface_stdout.queries[0].name, "get_item");

    let iface_path = dir.path().join("interface.json");
    let to_file = run(&[
        "compile",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--interface-out",
        iface_path.to_str().unwrap(),
    ]);
    assert_ok(&to_file);
    assert!(stdout_str(&to_file).is_empty(), "expected empty stdout");
    let iface_file: InterfaceSchema =
        serde_json::from_str(&fs::read_to_string(&iface_path).unwrap()).unwrap();
    assert_eq!(iface_stdout.content_hash, iface_file.content_hash);
}

#[test]
fn compile_module_out_excludes_suite_blocks_from_content_hash() {
    let dir = TempDir::new("compile_strip_suite");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let base_src = r#"
import schema::items;
query list_items() { items.map(\i -> { id: i.id }) }
"#;
    let with_suite_src = format!(
        "{base_src}\nsuite s {{\n    test ok() {{ assert_eq(1, 1); }}\n}}\n"
    );
    let plain = dir.write("plain.rpcql", base_src);
    let tested = dir.write("tested.rpcql", &with_suite_src);
    let mod_plain = dir.path().join("plain.rpcqlc");
    let mod_tested = dir.path().join("tested.rpcqlc");

    assert_ok(&run(&[
        "compile",
        plain.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--interface-out",
        dir.path().join("p.json").to_str().unwrap(),
        "--module-out",
        mod_plain.to_str().unwrap(),
    ]));
    assert_ok(&run(&[
        "compile",
        tested.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--interface-out",
        dir.path().join("t.json").to_str().unwrap(),
        "--module-out",
        mod_tested.to_str().unwrap(),
    ]));

    let m1: CompiledModule =
        serde_json::from_str(&fs::read_to_string(&mod_plain).unwrap()).unwrap();
    let m2: CompiledModule =
        serde_json::from_str(&fs::read_to_string(&mod_tested).unwrap()).unwrap();
    assert_eq!(m1.content_hash().unwrap(), m2.content_hash().unwrap());
}

#[test]
fn compile_pg_sql_out_defaults_module_name_escapes_quotes_and_rejects_mysql_mariadb() {
    let dir = TempDir::new("compile_pg_sql");
    let pg_ddl = dir.write("pg.sql", simple_items_ddl("postgres"));
    let src = dir.write(
        "inventory_api.rpcql",
        "import schema::items;\nquery list() { items.map(\\i -> { id: i.id }) }\n",
    );
    let sql_default = dir.path().join("default.sql");
    let iface = dir.path().join("iface.json");

    assert_ok(&run(&[
        "compile",
        src.to_str().unwrap(),
        "--dialect",
        "postgres",
        "--ddl",
        pg_ddl.to_str().unwrap(),
        "--interface-out",
        iface.to_str().unwrap(),
        "--pg-sql-out",
        sql_default.to_str().unwrap(),
    ]));
    let default_contents = fs::read_to_string(&sql_default).unwrap();
    assert!(default_contents.contains("'inventory_api'"), "{default_contents}");

    let sql_quoted = dir.path().join("quoted.sql");
    assert_ok(&run(&[
        "compile",
        src.to_str().unwrap(),
        "--dialect",
        "postgres",
        "--ddl",
        pg_ddl.to_str().unwrap(),
        "--interface-out",
        iface.to_str().unwrap(),
        "--pg-sql-out",
        sql_quoted.to_str().unwrap(),
        "--module-name",
        "a'b",
    ]));
    let quoted_contents = fs::read_to_string(&sql_quoted).unwrap();
    assert!(quoted_contents.contains("'a''b'"), "{quoted_contents}");

    for dialect in ["mysql", "mariadb"] {
        let my_ddl = dir.write(&format!("{dialect}.sql"), simple_items_ddl(dialect));
        let rejected = run(&[
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            dialect,
            "--ddl",
            my_ddl.to_str().unwrap(),
            "--pg-sql-out",
            dir.path().join("nope.sql").to_str().unwrap(),
        ]);
        assert_err(&rejected);
        assert!(stderr_str(&rejected).contains("--pg-sql-out"));
    }
}

#[test]
fn compile_pg_versioned_requires_pg_sql_out() {
    let dir = TempDir::new("compile_pg_ver_req");
    let (ddl, src) = write_simple_project(&dir, "postgres");

    let out = run(&[
        "compile",
        src.to_str().unwrap(),
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--pg-versioned",
    ]);
    assert_err(&out);
}

#[test]
fn compile_imported_module_error_includes_path_and_line() {
    let dir = TempDir::new("compile_imp_err");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let helper = dir.write(
        "helper.rpcql",
        "// line 1\n// line 2\nfn broken() -> int { \"oops\" }\n",
    );
    let main = dir.write("main.rpcql", "import helper;\nquery q() -> int { helper::broken() }\n");

    let out = run(&[
        "compile",
        main.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_err(&out);
    let err = stderr_str(&out);
    assert!(
        err.contains(&format!("{}:3:", helper.display())),
        "expected path and line 3 in stderr:\n{err}"
    );
}

// ---------- explain CLI ----------

#[test]
fn explain_sqlite_default_memory_and_sql_only() {
    let dir = TempDir::new("explain_sqlite");
    let (ddl, src) = write_simple_project(&dir, "sqlite");

    let default_out = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[42]",
    ]);
    assert_ok(&default_out);
    let s = stdout_str(&default_out);
    assert!(s.contains("-- query get_item (sqlite, many)"), "{s}");
    assert!(s.contains("SELECT"), "{s}");
    assert!(s.contains("--   ?1 = 42"), "{s}");
    assert!(s.contains("-- explain:"), "{s}");
    assert!(s.contains("SEARCH items"), "{s}");

    let mem_out = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--db-url",
        ":memory:",
        "--args",
        "[42]",
    ]);
    assert_ok(&mem_out);
    assert!(stdout_str(&mem_out).contains("-- explain:"));

    let sql_only = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[42]",
        "--sql-only",
    ]);
    assert_ok(&sql_only);
    let so = stdout_str(&sql_only);
    assert!(so.contains("SELECT"), "{so}");
    assert!(so.contains("--   ?1 = 42"), "{so}");
    assert!(!so.contains("-- explain:"), "{so}");
}

#[test]
fn explain_sqlite_schema_json_requires_sql_only_or_db_url() {
    let dir = TempDir::new("explain_schema_json");
    let (_, src) = write_simple_project(&dir, "sqlite");
    let schema_json = dir.write("schema.json", &sample_schema_json(false));

    let no_flag = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--schema-json",
        schema_json.to_str().unwrap(),
        "--args",
        "[1]",
    ]);
    assert_err(&no_flag);
    assert!(stderr_str(&no_flag).contains("--ddl"));

    let with_sql_only = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--schema-json",
        schema_json.to_str().unwrap(),
        "--args",
        "[1]",
        "--sql-only",
    ]);
    assert_ok(&with_sql_only);
    assert!(stdout_str(&with_sql_only).contains("SELECT"));
}

#[test]
fn explain_errors_on_missing_or_conflicting_schema_flags() {
    let dir = TempDir::new("explain_schema_flags");
    let (ddl, src) = write_simple_project(&dir, "sqlite");
    let schema_json = dir.write("schema.json", &sample_schema_json(false));

    assert_err(&run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--sql-only",
    ]));

    assert_err(&run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--schema-json",
        schema_json.to_str().unwrap(),
        "--sql-only",
    ]));
}

#[test]
fn explain_args_positional_array_and_named_object_reordering() {
    let dir = TempDir::new("explain_args_order");
    let ddl = dir.write("schema.sql", simple_items_ddl("postgres"));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
query find(min_id: int, label: text) {
    items
        .filter(\i -> i.id >= min_id && i.name == label)
        .map(\i -> { id: i.id })
}
"#,
    );

    let pos = run(&[
        "explain",
        src.to_str().unwrap(),
        "find",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        r#"[10, "widget"]"#,
    ]);
    assert_ok(&pos);

    let named = run(&[
        "explain",
        src.to_str().unwrap(),
        "find",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        r#"{"label": "widget", "min_id": 10}"#,
    ]);
    assert_ok(&named);
    assert_eq!(stdout_str(&pos), stdout_str(&named));
    assert!(stdout_str(&pos).contains("--   $1 = 10"));
    assert!(stdout_str(&pos).contains("--   $2 = \"widget\""));
}

#[test]
fn explain_args_file_and_conflict_with_inline_args() {
    let dir = TempDir::new("explain_args_file");
    let (ddl, src) = write_simple_project(&dir, "sqlite");
    let arr_file = dir.write("arr.json", "[99]");
    let obj_file = dir.write("obj.json", r#"{"id": 99}"#);
    let bad_file = dir.write("bad.json", "[99,");

    let out_arr = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args-file",
        arr_file.to_str().unwrap(),
    ]);
    assert_ok(&out_arr);

    let out_obj = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args-file",
        obj_file.to_str().unwrap(),
    ]);
    assert_ok(&out_obj);
    assert_eq!(stdout_str(&out_arr), stdout_str(&out_obj));
    assert!(stdout_str(&out_arr).contains("--   ?1 = 99"));

    assert_err(&run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        "[99]",
        "--args-file",
        arr_file.to_str().unwrap(),
    ]));

    assert_err(&run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args-file",
        bad_file.to_str().unwrap(),
    ]));

    assert_err(&run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args-file",
        dir.path().join("missing.json").to_str().unwrap(),
    ]));
}

#[test]
fn explain_args_validation_errors() {
    let dir = TempDir::new("explain_bad_args");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
query q(id: int, opt: Maybe<text>) {
    items.filter(\i -> i.id == id).map(\i -> { id: i.id })
}
"#,
    );

    let invalid_cases = [
        "{bad json",
        "42",
        "\"hello\"",
        "true",
        "null",
        "[]",
        "[1]",
        "[1, null, 3]",
        r#"{"id": 1, "opt": null, "extra": 5}"#,
        r#"{"id": 1}"#,
        r#"{"opt": null}"#,
        r#"["not_an_int", null]"#,
    ];

    for raw in invalid_cases {
        let out = run(&[
            "explain",
            src.to_str().unwrap(),
            "q",
            "--ddl",
            ddl.to_str().unwrap(),
            "--sql-only",
            "--args",
            raw,
        ]);
        assert!(
            !out.status.success(),
            "expected `--args {raw}` to fail, stdout:\n{}",
            stdout_str(&out)
        );
    }

    let extra = run(&[
        "explain",
        src.to_str().unwrap(),
        "q",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        r#"{"id": 1, "opt": null, "extra": 5}"#,
    ]);
    assert!(stderr_str(&extra).contains("unknown argument `extra`"));

    let missing = run(&[
        "explain",
        src.to_str().unwrap(),
        "q",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        r#"{"id": 1}"#,
    ]);
    assert!(stderr_str(&missing).contains("missing required argument `opt`"));
}

#[test]
fn explain_composite_return_all_cardinalities() {
    let dir = TempDir::new("explain_composite");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;

struct Bundle {
    many_rows: rel { id: int },
    opt_row: First<{ id: int }>,
    one_row: One<{ id: int }>,
}

query bundle(target: int) -> Bundle {
    Bundle {
        many_rows: items.map(\i -> { id: i.id }),
        opt_row: items.filter(\i -> i.id == target).map(\i -> { id: i.id }).first(),
        one_row: items.filter(\i -> i.id == target).map(\i -> { id: i.id }).one(),
    }
}
"#,
    );

    let out = run(&[
        "explain",
        src.to_str().unwrap(),
        "bundle",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[5]",
    ]);
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(s.contains("[slot 1/3, many] (sqlite)"), "{s}");
    assert!(s.contains("[slot 2/3, optional] (sqlite)"), "{s}");
    assert!(s.contains("[slot 3/3, one] (sqlite)"), "{s}");
    assert!(s.contains("LIMIT 1"), "{s}");
    assert!(s.contains("LIMIT 2"), "{s}");
}

#[test]
fn explain_pure_script_query_reports_no_sql_without_pg_db_url() {
    let dir = TempDir::new("explain_pure_script");
    let ddl = dir.write("schema.sql", simple_items_ddl("postgres"));
    let src = dir.write("q.rpcql", "query label(flag: bool) -> text { if flag { \"a\" } else { \"b\" } }\n");

    let out = run(&[
        "explain",
        src.to_str().unwrap(),
        "label",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[true]",
    ]);
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(s.contains("no SQL statements"), "{s}");
}

#[test]
fn explain_noop_dynamic_update_and_active_update() {
    let dir = TempDir::new("explain_dyn_update");
    let ddl = dir.write("schema.sql", simple_items_ddl("postgres"));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;

type ItemRow = { id: int, name: text };

modify rename(id: int, next: Maybe<text>) {
    var updater: \ItemRow -> ItemRow = \r -> r;
    if let n = next {
        let prev = updater;
        updater = \r -> prev(r) { name: n };
    }
    items.filter(\r -> r.id == id).update(updater)
}
"#,
    );

    // No-op update succeeds even on postgres without --db-url or --sql-only.
    let noop = run(&[
        "explain",
        src.to_str().unwrap(),
        "rename",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[1, null]",
    ]);
    assert_ok(&noop);
    let ns = stdout_str(&noop);
    assert!(ns.contains("no-op (no columns assigned)"), "{ns}");

    let active = run(&[
        "explain",
        src.to_str().unwrap(),
        "rename",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        r#"[1, "bolt"]"#,
    ]);
    assert_ok(&active);
    let as_str = stdout_str(&active);
    assert!(as_str.contains("UPDATE"), "{as_str}");
    assert!(as_str.contains("\"bolt\""), "{as_str}");
}

#[test]
fn explain_empty_bulk_insert_is_noop_and_nonempty_emits_insert() {
    for dialect in ["sqlite", "postgres", "mysql", "mariadb"] {
        let dir = TempDir::new(&format!("explain_bulk_{dialect}"));
        let ddl = dir.write("schema.sql", simple_items_ddl(dialect));
        let src = dir.write(
            "q.rpcql",
            r#"
import schema::items;
struct NewItem { id: int, name: text }
modify add_many(rows: List<NewItem>) { items.insert(rows) }
"#,
        );

        let empty = run(&[
            "explain",
            src.to_str().unwrap(),
            "add_many",
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
            "--args",
            "[[]]",
        ]);
        assert_ok(&empty);
        let es = stdout_str(&empty);
        assert!(es.contains("no-op"), "{dialect}: {es}");
        assert!(!es.contains("INSERT"), "{dialect}: {es}");

        let one = run(&[
            "explain",
            src.to_str().unwrap(),
            "add_many",
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
            "--sql-only",
            "--args",
            r#"[[{"id": 1, "name": "a"}]]"#,
        ]);
        assert_ok(&one);
        let os = stdout_str(&one);
        assert!(os.contains("INSERT INTO"), "{dialect}: {os}");
        assert!(os.contains("\"a\""), "{dialect}: {os}");
    }
}

#[test]
fn explain_empty_bulk_insert_reason_mentions_empty_rows() {
    let dir = TempDir::new("explain_bulk_reason");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
struct NewItem { id: int, name: text }
modify add_many(rows: List<NewItem>) { items.insert(rows) }
"#,
    );

    let out = run(&[
        "explain",
        src.to_str().unwrap(),
        "add_many",
        "--ddl",
        ddl.to_str().unwrap(),
        "--args",
        "[[]]",
    ]);
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(s.contains("no-op"), "{s}");
    assert!(
        !s.contains("no columns assigned"),
        "empty bulk insert should not report `no columns assigned`: {s}"
    );
}

#[test]
fn explain_mariadb_and_mysql_lock_for_share() {
    let dir = TempDir::new("explain_locks");
    let ddl = dir.write("schema.sql", simple_items_ddl("mariadb"));

    let share_src = dir.write(
        "share.rpcql",
        r#"
import schema::items;
query q_share() { items.map(\i -> { id: i.id }).lock_for_share() }
query q_upd_nowait() { items.map(\i -> { id: i.id }).lock_for_update(nowait) }
query q_upd_skip() { items.map(\i -> { id: i.id }).lock_for_update(skip_locked) }
"#,
    );

    let maria_share = run(&[
        "explain",
        share_src.to_str().unwrap(),
        "q_share",
        "--dialect",
        "mariadb",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_ok(&maria_share);
    assert!(stdout_str(&maria_share).contains("LOCK IN SHARE MODE"));
    assert!(!stdout_str(&maria_share).contains("FOR SHARE"));

    let maria_upd_nw = run(&[
        "explain",
        share_src.to_str().unwrap(),
        "q_upd_nowait",
        "--dialect",
        "mariadb",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_ok(&maria_upd_nw);
    assert!(stdout_str(&maria_upd_nw).contains("FOR UPDATE NOWAIT"));

    let maria_upd_skip = run(&[
        "explain",
        share_src.to_str().unwrap(),
        "q_upd_skip",
        "--dialect",
        "mariadb",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_ok(&maria_upd_skip);
    assert!(stdout_str(&maria_upd_skip).contains("FOR UPDATE SKIP LOCKED"));

    let mysql_share = run(&[
        "explain",
        share_src.to_str().unwrap(),
        "q_share",
        "--dialect",
        "mysql",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_ok(&mysql_share);
    assert!(stdout_str(&mysql_share).contains("FOR SHARE"));

    for (name, clause, expected_sql) in [
        ("nowait", "nowait", "FOR SHARE NOWAIT"),
        ("skip_locked", "skip_locked", "FOR SHARE SKIP LOCKED"),
    ] {
        let mod_src = dir.write(
            &format!("share_{name}.rpcql"),
            &format!(
                "import schema::items;\nquery q() {{ items.map(\\i -> {{ id: i.id }}).lock_for_share({clause}) }}\n"
            ),
        );
        let maria_bad = run(&[
            "explain",
            mod_src.to_str().unwrap(),
            "q",
            "--dialect",
            "mariadb",
            "--ddl",
            ddl.to_str().unwrap(),
            "--sql-only",
        ]);
        assert_err(&maria_bad);
        assert!(stderr_str(&maria_bad).contains("lock_for_share"));

        let mysql_ok = run(&[
            "explain",
            mod_src.to_str().unwrap(),
            "q",
            "--dialect",
            "mysql",
            "--ddl",
            ddl.to_str().unwrap(),
            "--sql-only",
        ]);
        assert_ok(&mysql_ok);
        assert!(stdout_str(&mysql_ok).contains(expected_sql));
    }
}

#[test]
fn explain_postgres_enum_modify_casts_values() {
    let dir = TempDir::new("explain_pg_enum");
    let ddl = dir.write(
        "schema.sql",
        r#"
CREATE TYPE status_kind AS ENUM ('open', 'closed');
CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    status status_kind NOT NULL
);
"#,
    );
    let schema_json = dir.write("schema.json", &sample_schema_json(true));
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
struct NewItem { id: int, name: text, status: text }

modify create_one(id: int, name: text, status: text) {
    items.insert({ id: id, name: name, status: status })
}

modify set_status(id: int, status: text) {
    items.filter(\i -> i.id == id).update(\i -> i { status: status })
}

modify create_many(rows: List<NewItem>) {
    items.insert(rows)
}
"#,
    );

    for (flag, path) in [
        ("--ddl", ddl.to_str().unwrap()),
        ("--schema-json", schema_json.to_str().unwrap()),
    ] {
        let ins = run(&[
            "explain",
            src.to_str().unwrap(),
            "create_one",
            "--dialect",
            "postgres",
            flag,
            path,
            "--sql-only",
            "--args",
            r#"[1, "a", "open"]"#,
        ]);
        assert_ok(&ins);
        assert!(
            stdout_str(&ins).contains("CAST($"),
            "{flag}: {}",
            stdout_str(&ins)
        );
        assert!(
            stdout_str(&ins).contains("AS \"status_kind\")"),
            "{flag}: {}",
            stdout_str(&ins)
        );

        let upd = run(&[
            "explain",
            src.to_str().unwrap(),
            "set_status",
            "--dialect",
            "postgres",
            flag,
            path,
            "--sql-only",
            "--args",
            r#"[1, "closed"]"#,
        ]);
        assert_ok(&upd);
        assert!(stdout_str(&upd).contains("CAST($1 AS \"status_kind\")"));

        let bulk = run(&[
            "explain",
            src.to_str().unwrap(),
            "create_many",
            "--dialect",
            "postgres",
            flag,
            path,
            "--sql-only",
            "--args",
            r#"[[{"id": 1, "name": "a", "status": "open"}]]"#,
        ]);
        assert_ok(&bulk);
        assert!(stdout_str(&bulk).contains("AS \"status_kind\")"));
    }
}

#[test]
fn explain_list_null_and_empty_param_formatting() {
    let dir = TempDir::new("explain_param_fmt");
    let ddl = dir.write(
        "schema.sql",
        "CREATE TABLE items (id BIGINT PRIMARY KEY, note TEXT);\n",
    );
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
query none_params() { items.map(\i -> { id: i.id }) }
query by_ids(ids: List<int>) { items.filter(\i -> i.id in ids).map(\i -> { id: i.id }) }
query by_note(note: Maybe<text>) { items.filter(\i -> i.note == note).map(\i -> { id: i.id }) }
"#,
    );

    let none_out = run(&[
        "explain",
        src.to_str().unwrap(),
        "none_params",
        "--dialect",
        "sqlite",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_ok(&none_out);
    assert!(stdout_str(&none_out).contains("-- params: (none)"));

    let pg_list = run(&[
        "explain",
        src.to_str().unwrap(),
        "by_ids",
        "--dialect",
        "postgres",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        "[[1, 2]]",
    ]);
    assert_ok(&pg_list);
    assert!(stdout_str(&pg_list).contains("--   $1 = [1, 2]"));

    let sqlite_list = run(&[
        "explain",
        src.to_str().unwrap(),
        "by_ids",
        "--dialect",
        "sqlite",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        "[[10, 20]]",
    ]);
    assert_ok(&sqlite_list);
    assert!(stdout_str(&sqlite_list).contains("--   ?1 = 10"));
    assert!(stdout_str(&sqlite_list).contains("--   ?2 = 20"));

    let null_out = run(&[
        "explain",
        src.to_str().unwrap(),
        "by_note",
        "--dialect",
        "sqlite",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
        "--args",
        "[null]",
    ]);
    assert_ok(&null_out);
    assert!(stdout_str(&null_out).contains("--   ?1 = NULL"));
}

#[test]
fn explain_missing_db_url_error_for_network_dialects() {
    for dialect in ["postgres", "mysql", "mariadb"] {
        let dir = TempDir::new(&format!("explain_no_url_{dialect}"));
        let (ddl, src) = write_simple_project(&dir, dialect);

        let out = run(&[
            "explain",
            src.to_str().unwrap(),
            "get_item",
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
            "--args",
            "[1]",
        ]);
        assert_err(&out);
        let err = stderr_str(&out);
        assert!(err.contains("--db-url"), "{dialect}: {err}");
        assert!(err.contains("--sql-only"), "{dialect}: {err}");
    }
}

#[test]
fn explain_db_url_env_var_precedence() {
    let dir = TempDir::new("explain_env_url");
    let (ddl, src) = write_simple_project(&dir, "mysql");

    let both = rpcqlc_cmd()
        .env("RPCQL_DB_URL", "not-a-url-primary")
        .env("DATABASE_URL", "not-a-url-fallback")
        .args([
            "explain",
            src.to_str().unwrap(),
            "get_item",
            "--dialect",
            "mysql",
            "--ddl",
            ddl.to_str().unwrap(),
            "--args",
            "[1]",
        ])
        .output()
        .unwrap();
    assert_err(&both);
    assert!(stderr_str(&both).contains("not-a-url-primary"), "{}", stderr_str(&both));

    let fallback = rpcqlc_cmd()
        .env("DATABASE_URL", "not-a-url-fallback")
        .args([
            "explain",
            src.to_str().unwrap(),
            "get_item",
            "--dialect",
            "mysql",
            "--ddl",
            ddl.to_str().unwrap(),
            "--args",
            "[1]",
        ])
        .output()
        .unwrap();
    assert_err(&fallback);
    assert!(
        stderr_str(&fallback).contains("not-a-url-fallback"),
        "{}",
        stderr_str(&fallback)
    );
}

#[test]
fn explain_unknown_entry_error_lists_available_or_empty() {
    let dir = TempDir::new("explain_unknown_entry");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));

    let populated = dir.write(
        "pop.rpcql",
        r#"
import schema::items;
query q_one() { items.map(\i -> { id: i.id }) }
modify m_del(id: int) { items.filter(\i -> i.id == id).delete() }
"#,
    );
    let out = run(&[
        "explain",
        populated.to_str().unwrap(),
        "nope",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_err(&out);
    let err = stderr_str(&out);
    assert!(err.contains("unknown entry point `nope`"), "{err}");
    assert!(err.contains("q_one (query)"), "{err}");
    assert!(err.contains("m_del (modify)"), "{err}");

    let empty = dir.write("empty.rpcql", "// no entry points\n");
    let out_empty = run(&[
        "explain",
        empty.to_str().unwrap(),
        "nope",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_err(&out_empty);
    assert!(stderr_str(&out_empty).contains("defines no entry points"));
}

#[test]
fn explain_unknown_dialect_error() {
    let dir = TempDir::new("explain_unknown_dialect");
    let (ddl, src) = write_simple_project(&dir, "sqlite");

    let out = run(&[
        "explain",
        src.to_str().unwrap(),
        "get_item",
        "--dialect",
        "nosuchdb",
        "--ddl",
        ddl.to_str().unwrap(),
        "--sql-only",
    ]);
    assert_err(&out);
    assert!(stderr_str(&out).contains("nosuchdb"));
}

// ---------- test CLI ----------

#[test]
fn test_requires_ddl_flag() {
    let dir = TempDir::new("test_no_ddl");
    let src = dir.write("q.rpcql", "suite s { test ok() { assert_eq(1, 1); } }\n");

    let out = run(&["test", src.to_str().unwrap()]);
    assert_err(&out);
    assert!(stderr_str(&out).contains("--ddl"));
}

#[test]
fn test_discovers_standalone_and_nested_test_files_and_skips_hidden() {
    let dir = TempDir::new("test_discovery");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let entry = dir.write(
        "queries.rpcql",
        r#"
import schema::items;
query get_item(id: int) {
    items.filter(\i -> i.id == id).map(\i -> { id: i.id, name: i.name }).first()
}
"#,
    );
    dir.write(
        "items_test.rpcql",
        r#"
import queries::get_item;
suite sibling {
    db base {
        items { { id: 1, name: "alpha" } }
    }
    test finds_item() using base {
        assert_ne(get_item(1), unknown);
    }
}
"#,
    );
    dir.write(
        "nested/more_test.rpcql",
        r#"
suite nested_suite {
    test passes() {
        assert_eq(2 + 2, 4);
    }
}
"#,
    );
    dir.write(
        ".hidden/ignored_test.rpcql",
        r#"
suite should_not_run {
    test boom() {
        assert_eq(1, 2);
    }
}
"#,
    );

    let out = run(&[
        "test",
        entry.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(s.contains("sibling::finds_item ... ok"), "{s}");
    assert!(s.contains("nested_suite::passes ... ok"), "{s}");
    assert!(!s.contains("should_not_run"), "{s}");
    assert!(s.contains("test result: ok. 2 passed; 0 failed"), "{s}");
}

#[test]
fn test_standalone_test_file_as_entry() {
    let dir = TempDir::new("test_standalone_entry");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    dir.write(
        "queries.rpcql",
        "import schema::items;\nquery count_items() { items.aggregate(\\g -> { n: count() }).one() }\n",
    );
    let test_file = dir.write(
        "items_test.rpcql",
        r#"
suite only {
    test ok() { assert_eq(1, 1); }
}
"#,
    );

    let out = run(&[
        "test",
        test_file.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_ok(&out);
    assert!(stdout_str(&out).contains("1 passed; 0 failed"));
}

#[test]
fn test_filter_matches_subset_parameterized_case_and_empty_match() {
    let dir = TempDir::new("test_filter");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let src = dir.write(
        "q.rpcql",
        r#"
suite math {
    test add(x: int, expected: int) {
        assert_eq(x + 1, expected);
    } params {
        "case_a": (1, 2),
        "case_b": (9, 10),
    }

    test other() {
        assert_eq(3, 3);
    }
}
"#,
    );

    let by_case = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--filter",
        "case_b",
    ]);
    assert_ok(&by_case);
    let s_case = stdout_str(&by_case);
    assert!(s_case.contains("case_b"), "{s_case}");
    assert!(!s_case.contains("case_a"), "{s_case}");
    assert!(!s_case.contains("other"), "{s_case}");
    assert!(s_case.contains("1 passed; 0 failed"), "{s_case}");

    let by_name = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--filter",
        "other",
    ]);
    assert_ok(&by_name);
    assert!(stdout_str(&by_name).contains("1 passed; 0 failed"));

    let empty = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
        "--filter",
        "no_such_test_name",
    ]);
    assert_ok(&empty);
    assert!(stdout_str(&empty).contains("0 passed; 0 failed"));
}

#[test]
fn test_exit_code_nonzero_on_failure_and_reports_summary() {
    let dir = TempDir::new("test_failure");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let src = dir.write(
        "q.rpcql",
        r#"
suite mixed {
    test passes() { assert_eq(1, 1); }
    test fails() { assert_eq(1, 2); }
}
"#,
    );

    let out = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_err(&out);
    let s = stdout_str(&out);
    assert!(s.contains("mixed::passes ... ok"), "{s}");
    assert!(s.contains("mixed::fails ... FAILED"), "{s}");
    assert!(s.contains("test result: FAILED. 1 passed; 1 failed"), "{s}");
}

#[test]
fn test_empty_suite_and_no_suites_succeed_with_zero_counts() {
    let dir = TempDir::new("test_empty_suite");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let empty_suite = dir.write("empty.rpcql", "suite empty {}\n");

    let out1 = run(&[
        "test",
        empty_suite.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_ok(&out1);
    assert!(stdout_str(&out1).contains("test result: ok. 0 passed; 0 failed"));

    let dir2 = TempDir::new("test_no_suites");
    let ddl2 = dir2.write("schema.sql", simple_items_ddl("sqlite"));
    let no_suite = dir2.write("plain.rpcql", "query ping() -> int { 1 }\n");

    let out2 = run(&[
        "test",
        no_suite.to_str().unwrap(),
        "--ddl",
        ddl2.to_str().unwrap(),
    ]);
    assert_ok(&out2);
    assert!(stdout_str(&out2).contains("test result: ok. 0 passed; 0 failed"));
}

#[test]
fn test_missing_db_url_error_for_network_dialects() {
    for dialect in ["postgres", "mysql", "mariadb"] {
        let dir = TempDir::new(&format!("test_no_url_{dialect}"));
        let ddl = dir.write("schema.sql", simple_items_ddl(dialect));
        let src = dir.write("q.rpcql", "suite s { test ok() { assert_eq(1, 1); } }\n");

        let out = run(&[
            "test",
            src.to_str().unwrap(),
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
        ]);
        assert_err(&out);
        let err = stderr_str(&out);
        assert!(err.contains("--db-url"), "{dialect}: {err}");
        assert!(err.contains("RPCQL_TEST_DB_URL"), "{dialect}: {err}");
    }
}

#[test]
fn test_reads_rpcql_test_db_url_env_var() {
    let dir = TempDir::new("test_env_url");
    let ddl = dir.write("schema.sql", simple_items_ddl("mysql"));
    let src = dir.write("q.rpcql", "suite s { test ok() { assert_eq(1, 1); } }\n");

    let out = rpcqlc_cmd()
        .env("RPCQL_TEST_DB_URL", "not-a-valid-mysql-url")
        .args([
            "test",
            src.to_str().unwrap(),
            "--dialect",
            "mysql",
            "--ddl",
            ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_err(&out);
    let err = stderr_str(&out);
    assert!(!err.contains("is required"), "{err}");
    assert!(err.contains("not-a-valid-mysql-url"), "{err}");
}

#[test]
fn test_multiple_ddl_files_and_unknown_dialect() {
    let dir = TempDir::new("test_multi_ddl");
    let ddl1 = dir.write(
        "01.sql",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let ddl2 = dir.write(
        "02.sql",
        "ALTER TABLE items ADD COLUMN tag TEXT;\n",
    );
    let src = dir.write(
        "q.rpcql",
        r#"
import schema::items;
query by_tag(t: text) { items.filter(\i -> i.tag == t).map(\i -> { id: i.id }) }
suite s {
    db base { items { { id: 1, name: "a", tag: "hot" } } }
    test finds_by_tag() using base { assert_eq(len(by_tag("hot")), 1); }
}
"#,
    );

    let ok = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl1.to_str().unwrap(),
        "--ddl",
        ddl2.to_str().unwrap(),
    ]);
    assert_ok(&ok);
    assert!(stdout_str(&ok).contains("1 passed; 0 failed"));

    let bad = run(&[
        "test",
        src.to_str().unwrap(),
        "--dialect",
        "nosuchdb",
        "--ddl",
        ddl1.to_str().unwrap(),
        "--ddl",
        ddl2.to_str().unwrap(),
    ]);
    assert_err(&bad);
}

#[test]
fn test_bare_filename_entry_does_not_duplicate_suites() {
    let dir = TempDir::new("test_bare_entry");
    dir.write("schema.sql", simple_items_ddl("sqlite"));
    dir.write("queries.rpcql", "suite s { test ok() { assert_eq(1, 1); } }\n");

    let out = rpcqlc_cmd()
        .current_dir(dir.path())
        .args(["test", "queries.rpcql", "--ddl", "schema.sql"])
        .output()
        .unwrap();
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(
        s.contains("test result: ok. 1 passed; 0 failed"),
        "expected entry file's suite to run once, got:\n{s}"
    );
}

#[test]
fn test_error_in_sibling_module_includes_file_path_and_line() {
    let dir = TempDir::new("test_sibling_diag");
    let ddl = dir.write("schema.sql", simple_items_ddl("sqlite"));
    let entry = dir.write("main.rpcql", "query q() -> int { 1 }\n");
    let broken = dir.write(
        "broken_test.rpcql",
        "suite broken {\n    test bad() {\n        let x: int = \"nope\";\n        assert_eq(x, 1);\n    }\n}\n",
    );

    let out = run(&[
        "test",
        entry.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_err(&out);
    let err = stderr_str(&out);
    assert!(
        err.contains(&format!("{}:3:", broken.display())),
        "expected sibling file path and line 3 in stderr:\n{err}"
    );
}

#[test]
fn test_explain_mod_noop_and_single_row_returning() {
    let dir = TempDir::new("explain_noop_card");
    let noop_src = dir.write(
        "noop.rpcql",
        r#"
modify noop_count() -> mod int { mod::noop }
modify noop_first() -> mod First<{ id: int }> { mod::noop }
"#,
    );
    for dialect in ["sqlite", "postgres", "mysql", "mariadb"] {
        let ddl = dir.write(&format!("{dialect}.sql"), simple_items_ddl(dialect));
        // Omit `--db-url` and `--sql-only` to verify `mod::noop` executes no SQL or DB connection.
        let out_count = run(&[
            "explain",
            noop_src.to_str().unwrap(),
            "noop_count",
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
        ]);
        assert_ok(&out_count);
        let s_count = stdout_str(&out_count);
        assert!(
            s_count.contains(&format!("-- modify noop_count ({dialect}): no-op (mod::noop)")),
            "{dialect}:\n{s_count}"
        );
        for kw in ["INSERT", "UPDATE", "DELETE", "SELECT"] {
            assert!(!s_count.contains(kw), "{dialect} leaked SQL {kw}:\n{s_count}");
        }

        let out_first = run(&[
            "explain",
            noop_src.to_str().unwrap(),
            "noop_first",
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
        ]);
        assert_ok(&out_first);
        let s_first = stdout_str(&out_first);
        assert!(
            s_first.contains(&format!(
                "-- modify noop_first ({dialect}, optional): no-op (mod::noop)"
            )),
            "{dialect}:\n{s_first}"
        );
    }

    let ret_src = dir.write(
        "ret.rpcql",
        r#"
import schema::items;

modify ins_first(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name }).first()
}

modify ins_one(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name }).one()
}

modify ins_many(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name })
}
"#,
    );
    for dialect in ["sqlite", "postgres"] {
        let ddl = dir.path().join(format!("{dialect}.sql"));
        for (entry, expected_header) in [
            ("ins_first", format!("-- modify ins_first ({dialect}, optional)")),
            ("ins_one", format!("-- modify ins_one ({dialect}, one)")),
            ("ins_many", format!("-- modify ins_many ({dialect})")),
        ] {
            let out = run(&[
                "explain",
                ret_src.to_str().unwrap(),
                entry,
                "--dialect",
                dialect,
                "--ddl",
                ddl.to_str().unwrap(),
                "--sql-only",
                "--args",
                r#"[1, "alpha"]"#,
            ]);
            assert_ok(&out);
            let s = stdout_str(&out);
            let first_line = s.lines().next().unwrap_or("");
            assert_eq!(first_line, expected_header, "{dialect}/{entry}:\n{s}");
            assert!(s.contains("RETURNING"), "{dialect}/{entry}:\n{s}");
            assert!(
                !s.to_ascii_uppercase().contains("LIMIT"),
                "{dialect}/{entry} unexpectedly contained LIMIT:\n{s}"
            );
        }
    }
}

#[test]
fn test_compile_interface_json_cardinality_and_diagnostics() {
    let dir = TempDir::new("compile_card_diag");
    let ddl = dir.write(
        "schema.sql",
        r#"
CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE "type" (id INTEGER PRIMARY KEY, "type" TEXT NOT NULL);
"#,
    );
    let src = dir.write(
        "app.rpcql",
        r#"
import schema::items;
import schema::r#type;

struct NewItem { id: int, name: text }
struct Boxed { v: Maybe<int> }
type ItemRow = rowof(items);
struct ListRawOut {
    rows: rel rowof(items) { -name },
    types: rel { id: int, r#type: text },
    same: bool,
}

fn drop_name(r: rel ItemRow) -> rel rowof(items) { -name } {
    r.map(\i -> i { -name })
}

query list_raw(id: int) -> ListRawOut {
    let a = Boxed { v: unknown };
    let b = Boxed { v: unknown };
    ListRawOut {
        rows: drop_name(items.filter(\i -> i.id == id).map(\i -> { i.id, i.name })),
        types: r#type.sort(:r#type asc).map(\t -> { id: t.id, r#type: t.r#type }),
        same: a == b,
    }
}

modify noop_count() -> mod int { mod::noop }

modify ins_struct(row: NewItem) { items.insert(row) }

modify ins_many(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name })
}

modify ins_first(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name }).first()
}

modify ins_one(id: int, name: text) {
    items.insert({ id, name }).returning(\r -> { r.id, r.name }).one()
}
"#,
    );

    for dialect in ["sqlite", "postgres"] {
        let iface_path = dir.path().join(format!("interface_{dialect}.json"));
        let out = run(&[
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            dialect,
            "--ddl",
            ddl.to_str().unwrap(),
            "--interface-out",
            iface_path.to_str().unwrap(),
        ]);
        assert_ok(&out);
        let iface: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&iface_path).unwrap()).unwrap();
        let mods = iface["modifications"].as_array().unwrap();
        let find_mod = |name: &str| {
            mods.iter()
                .find(|m| m["name"] == name)
                .unwrap_or_else(|| panic!("{dialect}: missing modify `{name}`"))
        };
        let many_ret = find_mod("ins_many")["returns"].as_object().unwrap();
        assert_eq!(many_ret["kind"], "rows");
        assert!(
            !many_ret.contains_key("cardinality"),
            "{dialect}: expected `cardinality` omitted for mod rel, got: {many_ret:?}"
        );
        assert_eq!(find_mod("ins_first")["returns"]["kind"], "rows");
        assert_eq!(find_mod("ins_first")["returns"]["cardinality"], "optional");
        assert_eq!(find_mod("ins_one")["returns"]["kind"], "rows");
        assert_eq!(find_mod("ins_one")["returns"]["cardinality"], "one");
        assert_eq!(find_mod("noop_count")["returns"]["kind"], "count");
    }

    for (label, bad_src, expected_substr) in [
        (
            "coalesce_or",
            "query q(a: Maybe<bool>, b: bool) { a ?? b || false }",
            "parentheses",
        ),
        (
            "coalesce_and",
            "query q(a: Maybe<bool>, b: bool) { a ?? b && true }",
            "parentheses",
        ),
        (
            "coalesce_eq",
            "query q(a: Maybe<int>) { a ?? 1 == 2 }",
            "parentheses",
        ),
        (
            "coalesce_in",
            "query q(a: Maybe<int>) { a ?? 1 in [1] }",
            "parentheses",
        ),
        (
            "noop_one",
            "modify m() -> mod One<{ id: int }> { mod::noop }",
            "0 rows",
        ),
    ] {
        let bad_path = dir.write(&format!("bad_{label}.rpcql"), bad_src);
        let out = run(&[
            "compile",
            bad_path.to_str().unwrap(),
            "--dialect",
            "sqlite",
            "--ddl",
            ddl.to_str().unwrap(),
        ]);
        assert_err(&out);
        let err = stderr_str(&out);
        assert!(
            err.contains(expected_substr),
            "{label}: expected `{expected_substr}` in stderr:\n{err}"
        );
    }
}

#[test]
fn test_sqlite_suite_end_to_end_polish_features() {
    let dir = TempDir::new("sqlite_e2e_polish");
    let ddl = dir.write(
        "schema.sql",
        r#"
CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE "type" (id INTEGER PRIMARY KEY, "type" TEXT NOT NULL);
"#,
    );
    let src = dir.write(
        "suite.rpcql",
        r#"
import schema::items;
import schema::r#type;

struct NewItem { id: int, name: text }
struct Wrap { v: Maybe<int> }
type ItemRow = rowof(items);

fn ordered_items() -> rel ItemRow { items.sort(:id asc) }
query all_items() -> rel ItemRow { ordered_items().map(\r -> { r.id, r.name }) }
query all_types() { r#type.sort(:r#type asc).map(\t -> { id: t.id, r#type: t.r#type }) }

modify noop_m() -> mod int { mod::noop }
modify add_struct(row: NewItem) { items.insert(row) }
modify add_first(row: NewItem) -> mod First<{ id: int, name: text }> {
    items.insert(row).on_conflict(:id).returning(\r -> { r.id, r.name }).first()
}
modify add_one(row: NewItem) -> mod One<{ id: int, name: text }> {
    items.insert(row).on_conflict(:id).returning(\r -> { r.id, r.name }).one()
}

suite s {
    db d {
        r#type { { id: 2, r#type: "b" } }
    }

    test e2e() using d {
        assert_eq(noop_m(), 0);
        let id = 1;
        let name = "seeded";
        seed items { { id, name } };
        seed r#type { { id: 1, r#type: "a" } };

        assert_eq(add_struct(NewItem { id: 2, name: "two" }), 1);
        assert_eq(add_first(NewItem { id: 1, name: "dup" }), unknown);
        assert_eq(add_first(NewItem { id: 3, name: "three" }), { id: 3, name: "three" });
        assert_err(add_one(NewItem { id: 1, name: "dup" }));
        assert_eq(add_one(NewItem { id: 4, name: "four" }), { id: 4, name: "four" });

        assert_eq(all_items(), [
            { id: 1, name: "seeded" },
            { id: 2, name: "two" },
            { id: 3, name: "three" },
            { id: 4, name: "four" },
        ]);
        assert_eq(all_types(), [
            { id: 1, r#type: "a" },
            { id: 2, r#type: "b" },
        ]);
        assert_eq(Wrap { v: unknown } == Wrap { v: unknown }, true);
    }
}
"#,
    );
    let out = run(&[
        "test",
        src.to_str().unwrap(),
        "--ddl",
        ddl.to_str().unwrap(),
    ]);
    assert_ok(&out);
    let s = stdout_str(&out);
    assert!(
        s.contains("test result: ok. 1 passed; 0 failed"),
        "unexpected test output:\n{s}"
    );
}

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const ALL_LANGS: [&str; 6] = ["rust", "go", "python", "java", "kotlin", "typescript"];
const ALL_DIALECTS: [&str; 4] = ["sqlite", "postgres", "mysql", "mariadb"];
const MODULE_DIALECTS: [&str; 3] = ["sqlite", "mysql", "mariadb"];

fn rpcql_gen_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql-gen"))
}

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

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_gen_polish_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_gen_iface(
    dir: &TempDir,
    iface: &Value,
    lang: &str,
    include_module: bool,
    extra_args: &[&str],
) -> Output {
    let iface_path = dir.write("interface.json", &serde_json::to_string_pretty(iface).unwrap());
    let mut cmd = Command::new(rpcql_gen_bin());
    cmd.args([
        "--interface-json",
        iface_path.to_str().unwrap(),
        "--lang",
        lang,
    ]);
    if include_module {
        let mod_path = dir.write("module.rpcqlc", r#"{"version":0,"modules":{}}"#);
        cmd.args(["--module-in", mod_path.to_str().unwrap()]);
    }
    cmd.args(extra_args);
    cmd.output().unwrap()
}

fn run_gen_iface_ok(
    dir: &TempDir,
    iface: &Value,
    lang: &str,
    include_module: bool,
    extra_args: &[&str],
) -> String {
    let out = run_gen_iface(dir, iface, lang, include_module, extra_args);
    assert!(
        out.status.success(),
        "rpcql-gen ({lang}, args={extra_args:?}) failed (status={}):\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn needs_module(dialect: &str) -> bool {
    matches!(dialect, "sqlite" | "mysql" | "mariadb")
}

fn minimal_iface(dialect: &str) -> Value {
    json!({
        "format_version": 0,
        "dialect": dialect,
        "content_hash": "abcdef0123456789abcdef0123456789",
        "structs": [],
        "enums": [],
        "queries": [
            {
                "name": "ping",
                "params": [
                    { "name": "id", "type": { "kind": "scalar", "name": "int" } }
                ],
                "returns": {
                    "fields": {
                        "id": { "kind": "scalar", "name": "int" },
                        "label": { "kind": "scalar", "name": "text" }
                    }
                }
            }
        ],
        "modifications": [
            {
                "name": "touch",
                "params": [
                    { "name": "id", "type": { "kind": "scalar", "name": "int" } }
                ],
                "returns": { "kind": "count" }
            }
        ]
    })
}

fn check_python_syntax(code: &str) -> Result<(), String> {
    let dir = TempDir::new("py_check");
    let file = dir.write("gen.py", code);
    let out = Command::new("python3")
        .args([
            "-c",
            "import ast, sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())",
            file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

// --- Matrix: all 6 languages x 4 dialects ---

#[test]
fn matrix_all_languages_and_dialects_via_interface_json() {
    for dialect in ALL_DIALECTS {
        let iface = minimal_iface(dialect);
        for lang in ALL_LANGS {
            let dir = TempDir::new(&format!("mat_{lang}_{dialect}"));
            let code = run_gen_iface_ok(&dir, &iface, lang, needs_module(dialect), &[]);
            assert!(
                code.contains(&format!("dialect: {dialect}")),
                "{lang}/{dialect} missing dialect header:\n{code}"
            );
            let expected_driver = match (lang, dialect) {
                ("rust", "sqlite") => "rusqlite",
                ("rust", "postgres") => "tokio-postgres",
                ("rust", "mysql" | "mariadb") => "rpcql-mysql",
                ("go", "postgres") => "pgx",
                ("go", "sqlite") => "rpcql-sqlite",
                ("go", "mysql" | "mariadb") => "database-sql",
                ("python", "postgres") => "psycopg",
                ("python", "sqlite") => "rpcql-sqlite",
                ("python", "mysql" | "mariadb") => "dbapi",
                ("java", "postgres" | "mysql" | "mariadb") => "jdbc",
                ("java", "sqlite") => "rpcql-sqlite",
                ("kotlin", "postgres" | "mysql" | "mariadb") => "jdbc",
                ("kotlin", "sqlite") => "rpcql-sqlite",
                ("typescript", "postgres") => "pg",
                ("typescript", "sqlite") => "rpcql-sqlite",
                ("typescript", "mysql" | "mariadb") => "mysql2",
                _ => unreachable!(),
            };
            assert!(
                code.contains(&format!("driver: {expected_driver}")),
                "{lang}/{dialect} expected default driver `{expected_driver}`:\n{code}"
            );
        }
    }
}

#[test]
fn mariadb_end_to_end_via_rpcqlc_for_all_languages() {
    let dir = TempDir::new("mariadb_e2e");
    let ddl = dir.write(
        "schema.sql",
        "CREATE TABLE items (id INT PRIMARY KEY, name VARCHAR(100) NOT NULL);",
    );
    let src = dir.write(
        "items.rpcql",
        "import schema::items;\nquery list() { items.map(\\r -> { id: r.id, name: r.name }) }\n",
    );
    for lang in ALL_LANGS {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args([
                "--lang",
                lang,
                "--dialect",
                "mariadb",
                "--ddl",
                ddl.to_str().unwrap(),
                "--rpcqlc",
                rpcqlc_bin().to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mariadb e2e {lang} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let code = String::from_utf8(out.stdout).unwrap();
        assert!(code.contains("dialect: mariadb"), "{lang} missing mariadb header");
    }
}

#[test]
fn mariadb_rejects_returning_for_all_languages() {
    let iface = json!({
        "format_version": 0,
        "dialect": "mariadb",
        "content_hash": "abcdef0123456789",
        "modifications": [
            {
                "name": "ins",
                "params": [],
                "returns": {
                    "kind": "rows",
                    "fields": { "id": { "kind": "scalar", "name": "int" } }
                }
            }
        ]
    });
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("mariadb_ret_{lang}"));
        let out = run_gen_iface(&dir, &iface, lang, true, &[]);
        assert!(!out.status.success(), "{lang}/mariadb unexpectedly allowed RETURNING");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("RETURNING") || stderr.contains("returning"),
            "{lang}/mariadb unexpected stderr: {stderr}"
        );
    }
}

#[test]
fn missing_module_in_rejected_for_embedded_dialects() {
    for dialect in MODULE_DIALECTS {
        let iface = minimal_iface(dialect);
        for lang in ALL_LANGS {
            let dir = TempDir::new(&format!("nomod_{lang}_{dialect}"));
            let out = run_gen_iface(&dir, &iface, lang, false, &[]);
            assert!(
                !out.status.success(),
                "{lang}/{dialect} succeeded without --module-in"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("module") || stderr.contains("--module-in"),
                "{lang}/{dialect} unexpected stderr: {stderr}"
            );
        }
    }
}

// --- Reserved keyword escaping ---

#[test]
fn rust_escapes_standard_keywords_with_raw_ident() {
    let dir = TempDir::new("rs_kw");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "type",
                "fields": [
                    { "name": "match", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "async", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "gen", "type": { "kind": "scalar", "name": "bool" } },
                    { "name": "in", "type": { "kind": "scalar", "name": "int" } }
                ]
            }
        ],
        "enums": [
            {
                "name": "fn",
                "variants": [
                    { "name": "loop", "kind": "unit" },
                    { "name": "ref", "kind": "tuple", "fields": [{ "kind": "scalar", "name": "int" }] }
                ]
            }
        ],
        "queries": [
            {
                "name": "where",
                "params": [
                    { "name": "move", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "yield", "type": { "kind": "scalar", "name": "text" } }
                ],
                "returns": {
                    "fields": {
                        "struct": { "kind": "scalar", "name": "int" },
                        "mod": { "kind": "scalar", "name": "text" }
                    }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(code.contains("pub struct r#type"), "{code}");
    assert!(code.contains("pub r#match: i64"), "{code}");
    assert!(code.contains("pub r#async: String"), "{code}");
    assert!(code.contains("pub r#gen: bool"), "{code}");
    assert!(code.contains("pub r#in: i64"), "{code}");
    assert!(code.contains("pub enum r#fn"), "{code}");
    assert!(code.contains("r#loop,"), "{code}");
    assert!(code.contains("r#ref(i64),"), "{code}");
    assert!(code.contains("pub async fn r#where(&self, r#move: i64, r#yield: String)"), "{code}");
    assert!(code.contains("pub r#struct: i64"), "{code}");
    assert!(code.contains("pub r#mod: String"), "{code}");
}

#[test]
fn rust_forbids_illegal_raw_identifiers() {
    let dir = TempDir::new("rs_bad_raw");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Self",
                "fields": [
                    { "name": "self", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "crate", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "super", "type": { "kind": "scalar", "name": "int" } }
                ]
            }
        ],
        "queries": [
            {
                "name": "self",
                "params": [
                    { "name": "crate", "type": { "kind": "scalar", "name": "int" } }
                ],
                "returns": {
                    "fields": { "super": { "kind": "scalar", "name": "int" } }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    for illegal in ["r#self", "r#Self", "r#crate", "r#super"] {
        assert!(
            !code.contains(illegal),
            "generated Rust code contains illegal raw identifier `{illegal}`:\n{code}"
        );
    }
}

#[test]
fn go_escapes_keywords_and_shadowed_locals_and_package_names() {
    let dir = TempDir::new("go_kw");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "type",
                "fields": [
                    { "name": "func", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "map", "type": { "kind": "scalar", "name": "text" } }
                ]
            }
        ],
        "queries": [
            {
                "name": "select",
                "params": [
                    { "name": "type", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "func", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "ctx", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "err", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "rows", "type": { "kind": "scalar", "name": "int" } }
                ],
                "returns": {
                    "fields": {
                        "range": { "kind": "scalar", "name": "int" }
                    }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "go", false, &["--package-name", "func"]);
    assert!(code.contains("package funcpkg"), "{code}");
    assert!(code.contains("type Type struct"), "{code}");
    assert!(code.contains("Func int64 `json:\"func\"`"), "{code}");
    assert!(code.contains("type_ int64"), "{code}");
    assert!(code.contains("func_ string"), "{code}");
    assert!(code.contains("ctx_ int64"), "{code}");
    assert!(code.contains("err_ string"), "{code}");
    assert!(code.contains("rows_ int64"), "{code}");

    let digit_pkg = run_gen_iface_ok(&dir, &iface, "go", false, &["--package-name", "123app"]);
    assert!(digit_pkg.contains("package p123app"), "{digit_pkg}");
}

#[test]
fn go_escapes_param_named_error() {
    let dir = TempDir::new("go_err_param");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "name": "check",
                "params": [
                    { "name": "error", "type": { "kind": "scalar", "name": "text" } }
                ],
                "returns": {
                    "fields": { "ok": { "kind": "scalar", "name": "bool" } }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "go", false, &[]);
    assert!(
        !code.contains("error string) (zero []CheckRow, err error)"),
        "Go parameter `error` shadows predeclared return type `error`:\n{code}"
    );
}

#[test]
fn python_escapes_keywords_and_parses_cleanly() {
    let dir = TempDir::new("py_kw");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "None",
                "fields": [
                    { "name": "class", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "from", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "lambda", "type": { "kind": "scalar", "name": "bool" } }
                ]
            }
        ],
        "queries": [
            {
                "name": "import",
                "params": [
                    { "name": "def", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "self", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "in", "type": { "kind": "scalar", "name": "bool" } },
                    { "name": "_rpcql_x", "type": { "kind": "scalar", "name": "int" } }
                ],
                "returns": {
                    "fields": {
                        "return": { "kind": "scalar", "name": "int" },
                        "global": { "kind": "scalar", "name": "text" }
                    }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "python", false, &[]);
    assert!(code.contains("class None_:"), "{code}");
    assert!(code.contains("class_: int"), "{code}");
    assert!(code.contains("from_: str"), "{code}");
    assert!(code.contains("def import_(self, def_: int, self_: str, in_: bool, _rpcql_x_: int)"), "{code}");
    check_python_syntax(&code).expect("generated Python with keywords must parse cleanly");
}

#[test]
fn python_multi_module_escapes_keyword_submodules() {
    let dir = TempDir::new("py_mod_kw");
    let out_dir = dir.0.join("out");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "module": ["class"],
                "name": "ping",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    run_gen_iface_ok(&dir, &iface, "python", false, &["--out-dir", out_dir.to_str().unwrap()]);
    let init = fs::read_to_string(out_dir.join("__init__.py")).unwrap();
    check_python_syntax(&init)
        .unwrap_or_else(|e| panic!("__init__.py has syntax error:\n{e}\n---\n{init}"));
}

#[test]
fn java_and_kotlin_and_ts_escape_keywords() {
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Item",
                "fields": [
                    { "name": "class", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "default", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "fun", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "in", "type": { "kind": "scalar", "name": "bool" } },
                    { "name": "record", "type": { "kind": "scalar", "name": "text" } }
                ]
            }
        ],
        "queries": [
            {
                "name": "class",
                "params": [
                    { "name": "default", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "in", "type": { "kind": "scalar", "name": "text" } },
                    { "name": "var", "type": { "kind": "scalar", "name": "bool" } }
                ],
                "returns": {
                    "fields": {
                        "return": { "kind": "scalar", "name": "int" }
                    }
                }
            }
        ]
    });

    let jdir = TempDir::new("java_kw");
    let java = run_gen_iface_ok(&jdir, &iface, "java", false, &[]);
    assert!(java.contains("long class_"), "{java}");
    assert!(java.contains("String default_"), "{java}");
    assert!(java.contains("String record_"), "{java}");
    assert!(java.contains("class_(long default_, String in, boolean var_)"), "{java}");

    let kdir = TempDir::new("kt_kw");
    let kt = run_gen_iface_ok(&kdir, &iface, "kotlin", false, &[]);
    assert!(kt.contains("val class_: Long"), "{kt}");
    assert!(kt.contains("val fun_: Long"), "{kt}");
    assert!(kt.contains("val in_: Boolean"), "{kt}");
    assert!(kt.contains("fun class_(default: Long, in_: String, var_: Boolean)"), "{kt}");

    let tdir = TempDir::new("ts_kw");
    let ts = run_gen_iface_ok(&tdir, &iface, "typescript", false, &[]);
    assert!(ts.contains("default_: number"), "{ts}");
    assert!(ts.contains("in_: string"), "{ts}");
    assert!(ts.contains("var_: boolean"), "{ts}");
}

#[test]
fn kotlin_multi_module_escapes_keyword_parent_segment() {
    let dir = TempDir::new("kt_mod_kw");
    let out_dir = dir.0.join("out");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "module": ["in", "items"],
                "name": "ping",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    run_gen_iface_ok(&dir, &iface, "kotlin", false, &["--out-dir", out_dir.to_str().unwrap()]);
    let file = fs::read_to_string(out_dir.join("in_/ItemsClient.kt")).unwrap();
    assert!(file.contains("package rpcql.in_"), "{file}");
}

#[test]
fn java_multi_module_escapes_keyword_parent_segment() {
    let dir = TempDir::new("java_mod_kw");
    let out_dir = dir.0.join("out");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "module": ["class", "items"],
                "name": "ping",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    let out = run_gen_iface(&dir, &iface, "java", false, &["--out-dir", out_dir.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "Java failed to escape keyword parent module segment:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn typescript_escapes_query_named_constructor() {
    let dir = TempDir::new("ts_ctor");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "name": "constructor",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "typescript", false, &[]);
    assert!(
        !code.contains("async constructor("),
        "TypeScript emitted illegal `async constructor(`:\n{code}"
    );
}

// --- Empty structs, enums, queries, and modules ---

#[test]
fn empty_structs_enums_and_queries_across_all_languages() {
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            { "name": "EmptyStruct", "fields": [] }
        ],
        "enums": [
            { "name": "EmptyEnum", "variants": [] },
            { "name": "EmptyGenEnum", "type_params": ["T"], "variants": [] },
            {
                "name": "MixedEmpty",
                "variants": [
                    { "name": "Unit", "kind": "unit" },
                    { "name": "EmptyTup", "kind": "tuple", "fields": [] },
                    { "name": "EmptyRec", "kind": "struct", "fields": [] }
                ]
            }
        ],
        "queries": [
            {
                "name": "empty_row",
                "params": [],
                "returns": { "fields": {} }
            }
        ]
    });
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("empty_{lang}"));
        let code = run_gen_iface_ok(&dir, &iface, lang, false, &[]);
        assert!(code.contains("1 AS") || code.contains("__empty"), "{lang}:\n{code}");
        if lang == "python" {
            check_python_syntax(&code).unwrap_or_else(|e| panic!("Python failed:\n{e}\n{code}"));
        }
        if lang == "kotlin" {
            assert!(!code.contains("data class EmptyStruct()"), "Kotlin empty data class:\n{code}");
        }
        if lang == "typescript" {
            assert!(code.contains("Record<string, never>"), "TS empty struct:\n{code}");
            assert!(code.contains("export type EmptyEnum = never;"), "TS empty enum:\n{code}");
        }
    }
}

#[test]
fn completely_empty_module_succeeds_across_all_languages_and_dialects() {
    for dialect in ALL_DIALECTS {
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": "abcdef012345"
        });
        for lang in ALL_LANGS {
            let dir = TempDir::new(&format!("all_empty_{lang}_{dialect}"));
            let code = run_gen_iface_ok(&dir, &iface, lang, needs_module(dialect), &[]);
            if lang == "python" {
                check_python_syntax(&code).unwrap();
            }
            assert!(!code.is_empty(), "{lang}/{dialect} produced empty output");
        }
    }
}

#[test]
fn python_empty_enum_with_whitespace_doc_parses() {
    let dir = TempDir::new("py_ws_doc");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "enums": [
            { "name": "Empty", "doc": "   \n  ", "variants": [] }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "python", false, &[]);
    check_python_syntax(&code)
        .unwrap_or_else(|e| panic!("Python empty enum with whitespace doc failed:\n{e}\n{code}"));
}

#[test]
fn invalid_driver_rejected_even_on_empty_module() {
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345"
    });
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("empty_drv_{lang}"));
        let out = run_gen_iface(&dir, &iface, lang, false, &["--driver", "nonexistent-driver"]);
        assert!(
            !out.status.success(),
            "{lang} silently accepted `--driver nonexistent-driver` on empty module"
        );
    }
}

// --- Deeply nested composite / tuple / list / Maybe / First / One returns ---

#[test]
fn deeply_nested_composite_returns_and_unit_and_singleton_tuple() {
    for dialect in ["postgres", "sqlite", "mysql"] {
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": "abcdef012345",
            "queries": [
                {
                    "name": "deep",
                    "params": [],
                    "returns": { "fields": {} },
                    "return_type": {
                        "kind": "tuple",
                        "items": [
                            {
                                "kind": "list",
                                "inner": {
                                    "kind": "maybe",
                                    "inner": {
                                        "kind": "rel",
                                        "cardinality": "optional",
                                        "row": { "id": { "kind": "scalar", "name": "int" } }
                                    }
                                }
                            },
                            {
                                "kind": "maybe",
                                "inner": {
                                    "kind": "record",
                                    "fields": {
                                        "one_row": {
                                            "kind": "rel",
                                            "cardinality": "one",
                                            "row": { "label": { "kind": "scalar", "name": "text" } }
                                        },
                                        "single": {
                                            "kind": "tuple",
                                            "items": [{ "kind": "scalar", "name": "int" }]
                                        },
                                        "nothing": { "kind": "unit" }
                                    }
                                }
                            }
                        ]
                    }
                },
                {
                    "name": "just_unit",
                    "params": [],
                    "returns": { "fields": {} },
                    "return_type": { "kind": "unit" }
                }
            ]
        });
        for lang in ALL_LANGS {
            let dir = TempDir::new(&format!("deep_{lang}_{dialect}"));
            let code = run_gen_iface_ok(&dir, &iface, lang, needs_module(dialect), &[]);
            assert!(code.contains("Deep1Row"), "{lang}/{dialect} missing Deep1Row:\n{code}");
            assert!(code.contains("Deep2Row"), "{lang}/{dialect} missing Deep2Row:\n{code}");
            assert!(code.contains("Deep2OneRowRow"), "{lang}/{dialect} missing Deep2OneRowRow:\n{code}");
            if lang == "python" {
                check_python_syntax(&code)
                    .unwrap_or_else(|e| panic!("Python deep/{dialect} failed:\n{e}\n{code}"));
            }
        }
    }
}

#[test]
fn synthesized_row_struct_avoids_collision_with_user_struct() {
    let dir = TempDir::new("row_collide");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "GetItemRow",
                "fields": [{ "name": "existing", "type": { "kind": "scalar", "name": "int" } }]
            }
        ],
        "queries": [
            {
                "name": "get_item",
                "params": [],
                "returns": { "fields": {} },
                "return_type": {
                    "kind": "rel",
                    "cardinality": "optional",
                    "row": { "id": { "kind": "scalar", "name": "int" } }
                }
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(code.contains("pub struct GetItemRow "), "{code}");
    assert!(code.contains("pub struct GetItemRow2 "), "{code}");
}

#[test]
fn nested_record_inside_rel_row_is_normalized() {
    let dir = TempDir::new("rel_in_rel");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "name": "nested",
                "params": [],
                "returns": { "fields": {} },
                "return_type": {
                    "kind": "rel",
                    "cardinality": "many",
                    "row": {
                        "id": { "kind": "scalar", "name": "int" },
                        "meta": {
                            "kind": "record",
                            "fields": { "tag": { "kind": "scalar", "name": "text" } }
                        }
                    }
                }
            }
        ]
    });
    let out = run_gen_iface(&dir, &iface, "rust", false, &[]);
    assert!(
        out.status.success(),
        "nested record inside Rel.row failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn generic_struct_with_rel_field_preserves_type_params_on_synthesized_row() {
    let dir = TempDir::new("gen_rel");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Wrapper",
                "type_params": ["T"],
                "fields": [
                    {
                        "name": "rows",
                        "type": {
                            "kind": "rel",
                            "cardinality": "many",
                            "row": { "val": { "kind": "type_param", "name": "T" } }
                        }
                    }
                ]
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(
        code.contains("pub struct WrapperRowsRow<T>"),
        "synthesized row struct dropped type param T:\n{code}"
    );
}

// --- Recursive enums and structs ---

#[test]
fn mutually_recursive_and_list_and_maybe_enums_and_structs() {
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Node",
                "fields": [
                    { "name": "val", "type": { "kind": "scalar", "name": "int" } },
                    { "name": "next", "type": { "kind": "maybe", "inner": { "kind": "struct", "name": "Node" } } },
                    { "name": "children", "type": { "kind": "list", "inner": { "kind": "struct", "name": "Node" } } }
                ]
            }
        ],
        "enums": [
            {
                "name": "Alpha",
                "variants": [
                    { "name": "Done", "kind": "unit" },
                    { "name": "ToBeta", "kind": "tuple", "fields": [{ "kind": "enum", "name": "Beta" }] },
                    { "name": "Opt", "kind": "tuple", "fields": [{ "kind": "maybe", "inner": { "kind": "enum", "name": "Alpha" } }] },
                    { "name": "Many", "kind": "tuple", "fields": [{ "kind": "list", "inner": { "kind": "enum", "name": "Alpha" } }] },
                    {
                        "name": "Bin",
                        "kind": "struct",
                        "fields": [
                            { "name": "left", "type": { "kind": "enum", "name": "Alpha" } },
                            { "name": "right", "type": { "kind": "enum", "name": "Beta" } }
                        ]
                    }
                ]
            },
            {
                "name": "Beta",
                "variants": [
                    { "name": "ToAlpha", "kind": "tuple", "fields": [{ "kind": "enum", "name": "Alpha" }] }
                ]
            }
        ]
    });
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("rec_{lang}"));
        let code = run_gen_iface_ok(&dir, &iface, lang, false, &[]);
        if lang == "rust" {
            assert!(code.contains("ToBeta(Box<Beta>)"), "{code}");
            assert!(code.contains("ToAlpha(Box<Alpha>)"), "{code}");
            assert!(code.contains("Opt(Option<Box<Alpha>>)"), "{code}");
            assert!(code.contains("Many(Vec<Alpha>)"), "{code}");
            assert!(code.contains("left: Box<Alpha>"), "{code}");
            assert!(code.contains("pub next: Option<Box<Node>>"), "{code}");
            assert!(code.contains("pub children: Vec<Node>"), "{code}");
        }
        if lang == "python" {
            check_python_syntax(&code).unwrap_or_else(|e| panic!("Python rec failed:\n{e}\n{code}"));
        }
    }
}

#[test]
fn rust_recursive_enum_inside_tuple_is_boxed() {
    let dir = TempDir::new("rs_rec_tup");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "enums": [
            {
                "name": "Expr",
                "variants": [
                    { "name": "Lit", "kind": "tuple", "fields": [{ "kind": "scalar", "name": "int" }] },
                    {
                        "name": "Pair",
                        "kind": "tuple",
                        "fields": [
                            {
                                "kind": "tuple",
                                "items": [
                                    { "kind": "enum", "name": "Expr" },
                                    { "kind": "enum", "name": "Expr" }
                                ]
                            }
                        ]
                    }
                ]
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(
        !code.contains("Pair((Expr, Expr))"),
        "recursive enum inside tuple was not boxed:\n{code}"
    );
}

#[test]
fn rust_recursive_enum_through_generic_struct_is_boxed() {
    let dir = TempDir::new("rs_rec_gen");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Wrapper",
                "type_params": ["T"],
                "fields": [{ "name": "val", "type": { "kind": "type_param", "name": "T" } }]
            }
        ],
        "enums": [
            {
                "name": "Expr",
                "variants": [
                    { "name": "Lit", "kind": "tuple", "fields": [{ "kind": "scalar", "name": "int" }] },
                    {
                        "name": "Wrap",
                        "kind": "tuple",
                        "fields": [
                            {
                                "kind": "struct",
                                "name": "Wrapper",
                                "args": [{ "kind": "enum", "name": "Expr" }]
                            }
                        ]
                    }
                ]
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(
        code.contains("Wrap(Box<Wrapper<Expr>>)") || code.contains("Wrap(Wrapper<Box<Expr>>)"),
        "recursive enum through generic struct was not boxed:\n{code}"
    );
}

#[test]
fn rust_recursive_enum_inside_double_maybe_is_boxed() {
    let dir = TempDir::new("rs_rec_mm");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "enums": [
            {
                "name": "Expr",
                "variants": [
                    { "name": "Lit", "kind": "unit" },
                    {
                        "name": "Deep",
                        "kind": "tuple",
                        "fields": [
                            {
                                "kind": "maybe",
                                "inner": {
                                    "kind": "maybe",
                                    "inner": { "kind": "enum", "name": "Expr" }
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "rust", false, &[]);
    assert!(
        !code.contains("Deep(Option<Option<Expr>>)"),
        "recursive enum inside nested Maybe was not boxed:\n{code}"
    );
}

// --- Custom scalar type overrides ---

#[test]
fn custom_scalar_type_overrides_all_languages_and_dialects() {
    let cfg = r#"
[rust.sqlite.types]
int = "u64"
[rust.mysql.types]
int = "i128"
[go.postgres.types]
timestamp = "time.Time"
[python.postgres.types]
numeric = "decimal.Decimal"
[java.mysql.types]
numeric = "java.math.BigDecimal"
[kotlin.mysql.types]
numeric = "java.math.BigDecimal"
[typescript.sqlite.types]
int = "bigint"
[typescript.mysql.types]
int = "bigint"
"#;
    let dir = TempDir::new("scalar_cfg");
    let cfg_path = dir.write("rpcql-gen.toml", cfg);
    let cfg_args = ["--config", cfg_path.to_str().unwrap()];

    let rs_sqlite = run_gen_iface_ok(&dir, &minimal_iface("sqlite"), "rust", true, &cfg_args);
    assert!(rs_sqlite.contains("pub id: u64"), "{rs_sqlite}");

    let rs_mysql = run_gen_iface_ok(&dir, &minimal_iface("mysql"), "rust", true, &cfg_args);
    assert!(rs_mysql.contains("pub id: i128"), "{rs_mysql}");

    let ts_sqlite = run_gen_iface_ok(&dir, &minimal_iface("sqlite"), "typescript", true, &cfg_args);
    assert!(ts_sqlite.contains("bigint"), "{ts_sqlite}");

    let ts_mysql = run_gen_iface_ok(&dir, &minimal_iface("mysql"), "typescript", true, &cfg_args);
    assert!(ts_mysql.contains("bigint"), "{ts_mysql}");

    let pg_iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Rec",
                "fields": [
                    { "name": "ts", "type": { "kind": "scalar", "name": "timestamp" } },
                    { "name": "amt", "type": { "kind": "scalar", "name": "numeric" } }
                ]
            }
        ]
    });
    let go_pg = run_gen_iface_ok(&dir, &pg_iface, "go", false, &cfg_args);
    assert!(go_pg.contains("\"time\""), "{go_pg}");
    assert!(go_pg.contains("Ts time.Time"), "{go_pg}");

    let py_pg = run_gen_iface_ok(&dir, &pg_iface, "python", false, &cfg_args);
    assert!(py_pg.contains("import decimal"), "{py_pg}");
    assert!(py_pg.contains("amt: decimal.Decimal"), "{py_pg}");

    let my_iface = json!({
        "format_version": 0,
        "dialect": "mysql",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Rec",
                "fields": [
                    { "name": "amt", "type": { "kind": "scalar", "name": "numeric" } }
                ]
            }
        ]
    });
    let java_my = run_gen_iface_ok(&dir, &my_iface, "java", true, &cfg_args);
    assert!(java_my.contains("java.math.BigDecimal amt"), "{java_my}");
    let kt_my = run_gen_iface_ok(&dir, &my_iface, "kotlin", true, &cfg_args);
    assert!(kt_my.contains("val amt: java.math.BigDecimal"), "{kt_my}");
}

#[test]
fn unknown_sqlite_scalar_is_rejected_and_config_errors_surface() {
    let dir = TempDir::new("scalar_err");
    let bad_sqlite = json!({
        "format_version": 0,
        "dialect": "sqlite",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "S",
                "fields": [{ "name": "x", "type": { "kind": "scalar", "name": "uuid" } }]
            }
        ]
    });
    for lang in ALL_LANGS {
        let out = run_gen_iface(&dir, &bad_sqlite, lang, true, &[]);
        assert!(!out.status.success(), "{lang}/sqlite unexpectedly accepted `uuid`");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unsupported SQLite scalar type"),
            "{lang}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let missing_cfg = run_gen_iface(
        &dir,
        &minimal_iface("postgres"),
        "rust",
        false,
        &["--config", dir.0.join("nope.toml").to_str().unwrap()],
    );
    assert!(!missing_cfg.status.success());

    let bad_toml = dir.write("bad.toml", "[rust\ninvalid");
    let out = run_gen_iface(
        &dir,
        &minimal_iface("postgres"),
        "rust",
        false,
        &["--config", bad_toml.to_str().unwrap()],
    );
    assert!(!out.status.success());

    let unknown_top = dir.write("unknown.toml", "[ruby]\nclient_name = \"X\"\n");
    let out = run_gen_iface(
        &dir,
        &minimal_iface("postgres"),
        "rust",
        false,
        &["--config", unknown_top.to_str().unwrap()],
    );
    assert!(!out.status.success());
}

#[test]
fn mariadb_scalar_type_override_in_config_is_applied() {
    let dir = TempDir::new("mariadb_cfg");
    let cfg_path = dir.write(
        "rpcql-gen.toml",
        "[rust.mariadb.types]\nint = \"u64\"\n",
    );
    let code = run_gen_iface_ok(
        &dir,
        &minimal_iface("mariadb"),
        "rust",
        true,
        &["--config", cfg_path.to_str().unwrap()],
    );
    assert!(
        code.contains("pub id: u64"),
        "[rust.mariadb.types] override was ignored:\n{code}"
    );
}

#[test]
fn go_custom_scalar_pointer_type_does_not_corrupt_import() {
    let dir = TempDir::new("go_ptr_cfg");
    let cfg_path = dir.write(
        "rpcql-gen.toml",
        "[go.postgres.types]\ntimestamp = \"*time.Time\"\n",
    );
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "Rec",
                "fields": [{ "name": "ts", "type": { "kind": "scalar", "name": "timestamp" } }]
            }
        ]
    });
    let code = run_gen_iface_ok(
        &dir,
        &iface,
        "go",
        false,
        &["--config", cfg_path.to_str().unwrap()],
    );
    assert!(
        !code.contains("\"*time\""),
        "Go emitted corrupted pointer import:\n{code}"
    );
    assert!(code.contains("\"time\""), "{code}");
}

// --- Doc comment escaping ---

#[test]
fn doc_comment_escaping_quotes_star_slash_newlines_backslashes() {
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "DocHolder",
                "doc": "Line one with \"quotes\" and 'single' and */ close\n\nLine two with \"\"\"triple\"\"\" and trailing \\ and ends with \"",
                "fields": [
                    {
                        "name": "x",
                        "type": { "kind": "scalar", "name": "int" },
                        "doc": "ends with quote\""
                    }
                ]
            }
        ],
        "queries": [
            {
                "name": "documented",
                "doc": "Query */ comment with \\backslash",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("doc_{lang}"));
        let code = run_gen_iface_ok(&dir, &iface, lang, false, &[]);
        match lang {
            "python" => {
                check_python_syntax(&code)
                    .unwrap_or_else(|e| panic!("Python doc escaping failed:\n{e}\n{code}"));
            }
            "java" | "kotlin" => {
                assert!(code.contains("*&#47;"), "{lang} did not escape `*/`:\n{code}");
            }
            "typescript" => {
                assert!(code.contains("*\\/"), "TS did not escape `*/`:\n{code}");
            }
            "rust" => {
                assert!(code.contains("/// Line one"), "{code}");
                assert!(code.contains("///\n"), "{code}");
            }
            "go" => {
                assert!(code.contains("// Line one"), "{code}");
                assert!(code.contains("//\n"), "{code}");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn java_javadoc_escapes_backslash_u() {
    let dir = TempDir::new("java_doc_u");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "PathDoc",
                "doc": "Located at C:\\users\\rpcql or \\u002a\\u002f",
                "fields": []
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "java", false, &[]);
    assert!(
        !code.contains("\\users") && !code.contains("\\u002a"),
        "Java Javadoc contains raw `\\u` escape:\n{code}"
    );
}

#[test]
fn kotlin_kdoc_escapes_nested_open_comment() {
    let dir = TempDir::new("kt_doc_open");
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "structs": [
            {
                "name": "NestedDoc",
                "doc": "Contains unclosed /* marker",
                "fields": []
            }
        ]
    });
    let code = run_gen_iface_ok(&dir, &iface, "kotlin", false, &[]);
    assert!(
        !code.contains("/** Contains unclosed /* marker */"),
        "Kotlin KDoc contains unescaped nested `/*`:\n{code}"
    );
}

// --- --interface-json error handling ---

#[test]
fn interface_json_error_cases() {
    let dir = TempDir::new("iface_err");

    let run_raw = |raw: &str, extra: &[&str]| {
        let p = dir.write("in.json", raw);
        let mut cmd = Command::new(rpcql_gen_bin());
        cmd.args(["--interface-json", p.to_str().unwrap()]);
        cmd.args(extra);
        cmd.output().unwrap()
    };

    // Malformed JSON and wrong root type.
    for bad in ["", "{", "[]", "null", r#"{"format_version": "0"}"#] {
        let out = run_raw(bad, &[]);
        assert!(!out.status.success(), "unexpectedly accepted: {bad}");
    }

    // Bad format_version values.
    for ver in [1u64, 2, 4294967295] {
        let raw = format!(
            r#"{{"format_version": {ver}, "dialect": "postgres", "content_hash": "abcdef012345"}}"#
        );
        let out = run_raw(&raw, &[]);
        assert!(!out.status.success(), "unexpectedly accepted version {ver}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("format_version"));
    }

    // Missing required fields.
    for missing in [
        r#"{"dialect": "postgres", "content_hash": "abcdef012345"}"#,
        r#"{"format_version": 0, "content_hash": "abcdef012345"}"#,
        r#"{"format_version": 0, "dialect": "postgres"}"#,
        r#"{"format_version": 0, "dialect": "postgres", "content_hash": "abcdef012345", "queries": [{"returns": {}}]}"#,
        r#"{"format_version": 0, "dialect": "postgres", "content_hash": "abcdef012345", "queries": [{"name": "q"}]}"#,
        r#"{"format_version": 0, "dialect": "postgres", "content_hash": "abcdef012345", "structs": [{"name": "S", "fields": [{"name": "x"}]}]}"#,
        r#"{"format_version": 0, "dialect": "postgres", "content_hash": "abcdef012345", "enums": [{"name": "E", "variants": [{"name": "A", "kind": "bogus"}]}]}"#,
    ] {
        let out = run_raw(missing, &[]);
        assert!(!out.status.success(), "unexpectedly accepted missing field: {missing}");
    }

    // Unknown dialect across all 6 languages.
    for dialect in ["oracle", "", "POSTGRES", "mssql"] {
        let raw = format!(
            r#"{{"format_version": 0, "dialect": "{dialect}", "content_hash": "abcdef012345"}}"#
        );
        for lang in ALL_LANGS {
            let out = run_raw(&raw, &["--lang", lang]);
            assert!(
                !out.status.success(),
                "{lang} unexpectedly accepted dialect `{dialect}`"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("unsupported dialect"),
                "{lang}/{dialect}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // Dialect mismatch with --dialect flag.
    let mismatch = run_raw(
        r#"{"format_version": 0, "dialect": "postgres", "content_hash": "abcdef012345"}"#,
        &["--dialect", "sqlite"],
    );
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("does not match"));

    // Missing interface file and missing module-in file.
    let no_file = Command::new(rpcql_gen_bin())
        .args(["--interface-json", dir.0.join("missing.json").to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!no_file.status.success());

    let valid_p = dir.write(
        "valid.json",
        r#"{"format_version": 0, "dialect": "sqlite", "content_hash": "abcdef012345"}"#,
    );
    let no_mod = Command::new(rpcql_gen_bin())
        .args([
            "--interface-json",
            valid_p.to_str().unwrap(),
            "--module-in",
            dir.0.join("missing.rpcqlc").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!no_mod.status.success());
}

#[test]
fn cli_flag_conflicts_and_multi_module_guard() {
    let dir = TempDir::new("cli_flags");
    let iface_p = dir.write(
        "iface.json",
        &serde_json::to_string(&minimal_iface("postgres")).unwrap(),
    );
    let src_p = dir.write("a.rpcql", "");

    // Positional source conflicts with --interface-json.
    let out = Command::new(rpcql_gen_bin())
        .args([src_p.to_str().unwrap(), "--interface-json", iface_p.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // --pg-versioned conflicts with --pg-schema.
    let out = Command::new(rpcql_gen_bin())
        .args([
            "--interface-json",
            iface_p.to_str().unwrap(),
            "--pg-versioned",
            "--pg-schema",
            "custom",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // Missing --dialect when compiling from .rpcql source.
    let out = Command::new(rpcql_gen_bin())
        .arg(&src_p)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--dialect"));

    // Multi-module interface rejected without --out-dir.
    let multi = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef012345",
        "queries": [
            {
                "module": ["sub"],
                "name": "q",
                "params": [],
                "returns": { "fields": { "id": { "kind": "scalar", "name": "int" } } }
            }
        ]
    });
    let out = run_gen_iface(&dir, &multi, "rust", false, &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--out-dir"));
}

// --- Driver selection errors ---

#[test]
fn driver_selection_errors_for_all_languages_and_dialects() {
    let bad_drivers = ["", "bogus", "unknown_drv"];
    for dialect in ALL_DIALECTS {
        let iface = minimal_iface(dialect);
        for lang in ALL_LANGS {
            let dir = TempDir::new(&format!("drv_{lang}_{dialect}"));
            let cross_driver = match (lang, dialect) {
                ("rust", "postgres") => "rusqlite",
                ("rust", "sqlite") => "tokio-postgres",
                ("rust", "mysql" | "mariadb") => "sqlx",
                ("go", "postgres") => "rpcql-sqlite",
                ("go", "sqlite") => "pgx",
                ("go", "mysql" | "mariadb") => "pgx",
                ("python", "postgres") => "dbapi",
                ("python", "sqlite") => "psycopg",
                ("python", "mysql" | "mariadb") => "psycopg-async",
                ("java", "sqlite") => "jdbc",
                ("java", _) => "rpcql-sqlite",
                ("kotlin", "sqlite") => "jdbc",
                ("kotlin", _) => "rpcql-sqlite",
                ("typescript", "postgres") => "mysql2",
                ("typescript", "sqlite") => "pg",
                ("typescript", "mysql" | "mariadb") => "pg",
                _ => unreachable!(),
            };
            for drv in bad_drivers.iter().copied().chain(std::iter::once(cross_driver)) {
                let out = run_gen_iface(&dir, &iface, lang, needs_module(dialect), &["--driver", drv]);
                assert!(
                    !out.status.success(),
                    "{lang}/{dialect} unexpectedly accepted driver `{drv}`"
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    stderr.contains("unsupported") && stderr.contains("driver"),
                    "{lang}/{dialect} driver `{drv}` unexpected stderr: {stderr}"
                );
            }
        }
    }
}

// --- --pg-versioned and custom --pg-schema names ---

#[test]
fn pg_versioned_and_custom_schema_names_across_all_languages() {
    let iface = minimal_iface("postgres");
    for lang in ALL_LANGS {
        let dir = TempDir::new(&format!("pgs_{lang}"));

        // Default schema is rpcql.
        let def = run_gen_iface_ok(&dir, &iface, lang, false, &[]);
        assert!(def.contains("rpcql"), "{lang} default schema:\n{def}");

        // --pg-versioned uses first 12 chars of content_hash.
        let ver = run_gen_iface_ok(&dir, &iface, lang, false, &["--pg-versioned"]);
        assert!(ver.contains("rpcql_abcdef012345"), "{lang} versioned:\n{ver}");
        assert!(!ver.contains("rpcql_abcdef0123456"), "{lang} versioned too long:\n{ver}");

        // Simple custom schema.
        let custom = run_gen_iface_ok(&dir, &iface, lang, false, &["--pg-schema", "my_custom"]);
        assert!(custom.contains("my_custom"), "{lang} custom schema:\n{custom}");

        // Schema containing double quote is SQL-escaped by doubling quotes.
        let quoted = run_gen_iface_ok(&dir, &iface, lang, false, &["--pg-schema", "a\"b"]);
        assert!(
            quoted.contains("a\"\"b") || quoted.contains("a\\\"\\\"b"),
            "{lang} did not double-quote schema:\n{quoted}"
        );

        // Schema containing % must be doubled in Python psycopg SQL.
        if lang == "python" {
            let pct = run_gen_iface_ok(&dir, &iface, lang, false, &["--pg-schema", "app%v1"]);
            assert!(pct.contains("app%%v1"), "Python did not escape `%`:\n{pct}");
            check_python_syntax(&pct).unwrap();
        }

        // Schema containing $ must be escaped in Kotlin string literal.
        if lang == "kotlin" {
            let dollar = run_gen_iface_ok(&dir, &iface, lang, false, &["--pg-schema", "app$1"]);
            assert!(dollar.contains("app\\$1"), "Kotlin did not escape `$`:\n{dollar}");
        }
    }
}

#[test]
fn pg_versioned_rejects_short_content_hash() {
    let dir = TempDir::new("pg_short_hash");
    for hash in ["", "abc", "0123456789a"] {
        let iface = json!({
            "format_version": 0,
            "dialect": "postgres",
            "content_hash": hash
        });
        let out = run_gen_iface(&dir, &iface, "rust", false, &["--pg-versioned"]);
        assert!(!out.status.success(), "unexpectedly accepted short hash `{hash}`");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("too short"), "unexpected stderr for `{hash}`: {stderr}");
    }
}

#[test]
fn pg_versioned_does_not_panic_on_multibyte_content_hash() {
    let dir = TempDir::new("pg_utf8_hash");
    // 1 ASCII byte + 6 two-byte chars = 13 bytes; byte 12 splits the final character.
    let iface = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "aéééééé"
    });
    let out = run_gen_iface(&dir, &iface, "rust", false, &["--pg-versioned"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked"),
        "rpcql-gen panicked on multi-byte content_hash:\n{stderr}"
    );
}

#[test]
fn modify_returning_cardinality_sanity_all_languages() {
    let dir = TempDir::new("mod_card");
    for dialect in ["postgres", "sqlite"] {
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": "abcdef0123456789",
            "structs": [
                {
                    "name": "Boxed",
                    "type_params": ["T"],
                    "fields": [{ "name": "val", "type": { "kind": "type_param", "name": "T" } }]
                }
            ],
            "modifications": [
                {
                    "name": "add_default",
                    "params": [],
                    "returns": { "kind": "rows", "fields": { "id": { "kind": "scalar", "name": "int" } } }
                },
                {
                    "name": "add_opt",
                    "params": [],
                    "returns": {
                        "kind": "rows",
                        "cardinality": "optional",
                        "fields": { "id": { "kind": "scalar", "name": "int" } }
                    }
                },
                {
                    "name": "add_one",
                    "params": [],
                    "returns": {
                        "kind": "rows",
                        "cardinality": "one",
                        "fields": { "id": { "kind": "scalar", "name": "int" } }
                    }
                },
                {
                    "name": "add_empty_opt",
                    "params": [],
                    "returns": { "kind": "rows", "cardinality": "optional", "fields": {} }
                }
            ]
        });
        for lang in ALL_LANGS {
            let code = run_gen_iface_ok(&dir, &iface, lang, needs_module(dialect), &[]);
            match lang {
                "rust" => {
                    assert!(code.contains("Result<Vec<AddDefaultRow>, Error>"), "{dialect}:\n{code}");
                    assert!(code.contains("Result<Option<AddOptRow>, Error>"), "{dialect}:\n{code}");
                    assert!(code.contains("Result<AddOneRow, Error>"), "{dialect}:\n{code}");
                    assert!(code.contains("Result<Option<AddEmptyOptRow>, Error>"), "{dialect}:\n{code}");
                    assert!(code.contains("Error::Decode("), "{dialect}:\n{code}");
                }
                "go" => {
                    assert!(code.contains("[]AddDefaultRow"), "{dialect}:\n{code}");
                    assert!(code.contains("*AddOptRow"), "{dialect}:\n{code}");
                    assert!(code.contains("AddOneRow, err error"), "{dialect}:\n{code}");
                    assert!(code.contains("\"fmt\""), "{dialect}:\n{code}");
                }
                "python" => {
                    assert!(code.contains("-> list[AddDefaultRow]:"), "{dialect}:\n{code}");
                    assert!(code.contains("-> AddOptRow | None:"), "{dialect}:\n{code}");
                    assert!(code.contains("-> AddOneRow:"), "{dialect}:\n{code}");
                    assert!(code.contains("raise ValueError("), "{dialect}:\n{code}");
                    check_python_syntax(&code).expect("generated Python must parse cleanly");
                }
                "java" => {
                    assert!(code.contains("public List<AddDefaultRow> addDefault("), "{dialect}:\n{code}");
                    assert!(code.contains("public AddOptRow addOpt("), "{dialect}:\n{code}");
                    assert!(code.contains("public AddOneRow addOne("), "{dialect}:\n{code}");
                    assert!(code.contains("isEmpty() ? null :"), "{dialect}:\n{code}");
                    if dialect == "postgres" {
                        assert!(code.contains("throw new SQLException("), "{code}");
                    } else {
                        assert!(code.contains("throw new IllegalStateException("), "{code}");
                    }
                }
                "kotlin" => {
                    assert!(code.contains("fun addDefault(): List<AddDefaultRow>"), "{dialect}:\n{code}");
                    assert!(code.contains("fun addOpt(): AddOptRow?"), "{dialect}:\n{code}");
                    assert!(code.contains("fun addOne(): AddOneRow"), "{dialect}:\n{code}");
                    assert!(code.contains(".firstOrNull()"), "{dialect}:\n{code}");
                    if dialect == "postgres" {
                        assert!(code.contains("throw SQLException("), "{code}");
                    } else {
                        assert!(code.contains("error("), "{code}");
                    }
                }
                "typescript" => {
                    assert!(code.contains("AddDefaultRow[]"), "{dialect}:\n{code}");
                    assert!(code.contains("AddOptRow | null"), "{dialect}:\n{code}");
                    assert!(code.contains("AddOneRow"), "{dialect}:\n{code}");
                    assert!(code.contains("_rpcqlRows[0] ?? null"), "{dialect}:\n{code}");
                    assert!(code.contains("throw new Error("), "{dialect}:\n{code}");
                }
                _ => unreachable!(),
            }
        }
    }

    // Ensure `one()`-only helpers/imports/variants stay omitted when no `one` modify exists.
    let opt_only = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef0123456789",
        "modifications": [
            {
                "name": "m_opt",
                "params": [],
                "returns": {
                    "kind": "rows",
                    "cardinality": "optional",
                    "fields": { "id": { "kind": "scalar", "name": "int" } }
                }
            }
        ]
    });
    assert!(!run_gen_iface_ok(&dir, &opt_only, "rust", false, &[]).contains("Decode("));
    assert!(!run_gen_iface_ok(&dir, &opt_only, "go", false, &[]).contains("\"fmt\""));
    assert!(!run_gen_iface_ok(&dir, &opt_only, "kotlin", false, &[]).contains("SQLException"));

    // Rust escapes raw-keyword type parameters consistently at declaration and use sites.
    let raw_tp = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": "abcdef0123456789",
        "structs": [
            {
                "name": "Boxed",
                "type_params": ["type"],
                "fields": [{ "name": "type", "type": { "kind": "type_param", "name": "type" } }]
            }
        ]
    });
    let rust_tp = run_gen_iface_ok(&dir, &raw_tp, "rust", false, &[]);
    assert!(rust_tp.contains("pub struct Boxed<r#type>"), "{rust_tp}");
    assert!(rust_tp.contains("pub r#type: r#type,"), "{rust_tp}");

    // MySQL and MariaDB continue rejecting returning modifies regardless of cardinality.
    for dialect in ["mysql", "mariadb"] {
        for cardinality in ["optional", "one"] {
            let bad = json!({
                "format_version": 0,
                "dialect": dialect,
                "content_hash": "abcdef0123456789",
                "modifications": [
                    {
                        "name": "m",
                        "params": [],
                        "returns": {
                            "kind": "rows",
                            "cardinality": cardinality,
                            "fields": { "id": { "kind": "scalar", "name": "int" } }
                        }
                    }
                ]
            });
            for lang in ALL_LANGS {
                let out = run_gen_iface(&dir, &bad, lang, true, &[]);
                assert!(!out.status.success(), "{dialect}/{cardinality}/{lang} unexpectedly succeeded");
            }
        }
    }
}

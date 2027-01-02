use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const ALL_LANGS: [&str; 6] = ["rust", "go", "python", "java", "kotlin", "typescript"];

const ALL_TARGETS: [(&str, &str, &str); 16] = [
    ("rust", "postgres", "tokio-postgres"),
    ("rust", "postgres", "postgres"),
    ("rust", "postgres", "sqlx"),
    ("rust", "sqlite", "rusqlite"),
    ("go", "postgres", "pgx"),
    ("go", "postgres", "database-sql"),
    ("go", "sqlite", "rpcql-sqlite"),
    ("python", "postgres", "psycopg"),
    ("python", "postgres", "psycopg-async"),
    ("python", "sqlite", "rpcql-sqlite"),
    ("java", "postgres", "jdbc"),
    ("java", "sqlite", "rpcql-sqlite"),
    ("kotlin", "postgres", "jdbc"),
    ("kotlin", "sqlite", "rpcql-sqlite"),
    ("typescript", "postgres", "pg"),
    ("typescript", "sqlite", "rpcql-sqlite"),
];

const CONTENT_HASH: &str = "abcdef0123456789abcdef0123456789";

fn rpcql_gen_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql-gen"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_gen_semantics_{name}_{}_{n}",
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

fn needs_module(dialect: &str) -> bool {
    matches!(dialect, "sqlite" | "mysql" | "mariadb")
}

fn run_gen(
    dir: &TempDir,
    iface: &Value,
    lang: &str,
    dialect: &str,
    driver: Option<&str>,
    extra_args: &[&str],
) -> Output {
    let iface_path = dir.write(
        "interface.json",
        &serde_json::to_string_pretty(iface).unwrap(),
    );
    let mut cmd = Command::new(rpcql_gen_bin());
    cmd.args([
        "--interface-json",
        iface_path.to_str().unwrap(),
        "--lang",
        lang,
    ]);
    if let Some(drv) = driver {
        cmd.args(["--driver", drv]);
    }
    if needs_module(dialect) {
        let mod_path = dir.write("module.rpcqlc", r#"{"version":0,"modules":{}}"#);
        cmd.args(["--module-in", mod_path.to_str().unwrap()]);
    }
    cmd.args(extra_args);
    cmd.output().unwrap()
}

fn run_gen_ok(
    dir: &TempDir,
    iface: &Value,
    lang: &str,
    dialect: &str,
    driver: &str,
    extra_args: &[&str],
) -> String {
    let out = run_gen(dir, iface, lang, dialect, Some(driver), extra_args);
    assert!(
        out.status.success(),
        "rpcql-gen ({lang}/{dialect}/{driver}, args={extra_args:?}) failed ({}):\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn check_python_syntax(code: &str, label: &str) {
    let dir = TempDir::new("py_ast");
    let file = dir.write("gen.py", code);
    let out = Command::new("python3")
        .args([
            "-c",
            "import ast, sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())",
            file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "generated Python ({label}) failed AST parse:\n{}\n---\n{code}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rows_return(fields: Value, cardinality: Option<&str>) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("kind".to_string(), json!("rows"));
    obj.insert("fields".to_string(), fields);
    if let Some(card) = cardinality {
        obj.insert("cardinality".to_string(), json!(card));
    }
    Value::Object(obj)
}

fn id_fields() -> Value {
    json!({
        "id": { "kind": "scalar", "name": "int" },
        "label": { "kind": "scalar", "name": "text" }
    })
}

fn multi_module_file(lang: &str) -> &'static str {
    match lang {
        "rust" => "billing.rs",
        "go" => "billing/billing.go",
        "python" => "billing.py",
        "java" => "BillingClient.java",
        "kotlin" => "BillingClient.kt",
        "typescript" => "billing.ts",
        _ => unreachable!(),
    }
}

#[test]
fn cardinality_all_languages_and_drivers() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("card_{lang}_{driver}"));
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "name": "bump_count",
                    "params": [],
                    "returns": { "kind": "count" }
                },
                {
                    "name": "add_default",
                    "params": [],
                    "returns": rows_return(id_fields(), None)
                },
                {
                    "name": "add_many",
                    "params": [],
                    "returns": rows_return(id_fields(), Some("many"))
                },
                {
                    "name": "add_opt",
                    "params": [],
                    "returns": rows_return(id_fields(), Some("optional"))
                },
                {
                    "name": "add_one",
                    "params": [],
                    "returns": rows_return(id_fields(), Some("one"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, lang, dialect, driver, &[]);
        let ctx = format!("{lang}/{dialect}/{driver}");

        match lang {
            "rust" => {
                let (fn_kw, recv) = match driver {
                    "tokio-postgres" | "sqlx" => ("pub async fn", "&self"),
                    "postgres" => ("pub fn", "&mut self"),
                    "rusqlite" => ("pub fn", "&self"),
                    _ => unreachable!(),
                };
                assert!(
                    code.contains(&format!("{fn_kw} add_default({recv}) -> Result<Vec<AddDefaultRow>, Error>")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{fn_kw} add_many({recv}) -> Result<Vec<AddManyRow>, Error>")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{fn_kw} add_opt({recv}) -> Result<Option<AddOptRow>, Error>")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{fn_kw} add_one({recv}) -> Result<AddOneRow, Error>")),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("Ok(__out.into_iter().next())"), "{ctx}:\n{code}");
                assert!(code.contains("if __out.len() != 1"), "{ctx}:\n{code}");
                assert!(code.contains("Error::Decode("), "{ctx}:\n{code}");
                assert!(code.contains("Ok(__out.into_iter().next().unwrap())"), "{ctx}:\n{code}");
            }
            "go" => {
                if dialect == "postgres" {
                    assert!(
                        code.contains("func (c *Client) AddDefault(ctx context.Context) (zero []AddDefaultRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddMany(ctx context.Context) (zero []AddManyRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddOpt(ctx context.Context) (zero *AddOptRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddOne(ctx context.Context) (zero AddOneRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(code.contains("return zero, fmt.Errorf("), "{ctx}:\n{code}");
                } else {
                    assert!(
                        code.contains("func (c *Client) AddDefault() ([]AddDefaultRow, error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddMany() ([]AddManyRow, error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddOpt() (*AddOptRow, error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) AddOne() (_zero AddOneRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(code.contains("return _zero, fmt.Errorf("), "{ctx}:\n{code}");
                }
                assert!(code.contains("if len(out) == 0"), "{ctx}:\n{code}");
                assert!(code.contains("return &out[0], nil"), "{ctx}:\n{code}");
                assert!(code.contains("if len(out) != 1"), "{ctx}:\n{code}");
                assert!(code.contains("return out[0], nil"), "{ctx}:\n{code}");
            }
            "python" => {
                let def_kw = if driver == "psycopg-async" { "async def" } else { "def" };
                assert!(
                    code.contains(&format!("{def_kw} add_default(self) -> list[AddDefaultRow]:")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{def_kw} add_many(self) -> list[AddManyRow]:")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{def_kw} add_opt(self) -> AddOptRow | None:")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("{def_kw} add_one(self) -> AddOneRow:")),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("return _rpcql_out[0] if _rpcql_out else None"), "{ctx}:\n{code}");
                assert!(code.contains("raise ValueError("), "{ctx}:\n{code}");
                check_python_syntax(&code, &ctx);
            }
            "java" => {
                let throws = if dialect == "postgres" { " throws SQLException" } else { "" };
                assert!(
                    code.contains(&format!("public List<AddDefaultRow> addDefault(){throws} {{")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("public List<AddManyRow> addMany(){throws} {{")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("public AddOptRow addOpt(){throws} {{")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains(&format!("public AddOneRow addOne(){throws} {{")),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains("return _rpcqlOut.isEmpty() ? null : _rpcqlOut.get(0);"),
                    "{ctx}:\n{code}"
                );
                if dialect == "postgres" {
                    assert!(code.contains("throw new SQLException("), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("throw new IllegalStateException("), "{ctx}:\n{code}");
                }
            }
            "kotlin" => {
                assert!(
                    code.contains("fun addDefault(): List<AddDefaultRow> {"),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains("fun addMany(): List<AddManyRow> {"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("fun addOpt(): AddOptRow? {"), "{ctx}:\n{code}");
                assert!(code.contains("fun addOne(): AddOneRow {"), "{ctx}:\n{code}");
                assert!(code.contains("_rpcqlOut.firstOrNull()"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("throw SQLException("), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("error("), "{ctx}:\n{code}");
                }
            }
            "typescript" => {
                if dialect == "postgres" {
                    assert!(
                        code.contains("async addDefault(): Promise<AddDefaultRow[]> {"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("async addMany(): Promise<AddManyRow[]> {"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("async addOpt(): Promise<AddOptRow | null> {"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("async addOne(): Promise<AddOneRow> {"),
                        "{ctx}:\n{code}"
                    );
                } else {
                    assert!(code.contains("addDefault(): AddDefaultRow[] {"), "{ctx}:\n{code}");
                    assert!(code.contains("addMany(): AddManyRow[] {"), "{ctx}:\n{code}");
                    assert!(code.contains("addOpt(): AddOptRow | null {"), "{ctx}:\n{code}");
                    assert!(code.contains("addOne(): AddOneRow {"), "{ctx}:\n{code}");
                }
                assert!(code.contains("return _rpcqlRows[0] ?? null;"), "{ctx}:\n{code}");
                assert!(
                    code.contains("if (_rpcqlRows.length !== 1 || _rpcqlFirst === undefined)"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("throw new Error("), "{ctx}:\n{code}");
            }
            _ => unreachable!(),
        }
    }

    let bad_dir = TempDir::new("card_invalid");
    let bad = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": CONTENT_HASH,
        "modifications": [
            {
                "name": "bad",
                "params": [],
                "returns": rows_return(id_fields(), Some("two"))
            }
        ]
    });
    let out = run_gen(&bad_dir, &bad, "rust", "postgres", None, &[]);
    assert!(!out.status.success(), "unknown cardinality must be rejected");
}

#[test]
fn cardinality_empty_returning_row_all_languages_and_drivers() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("empty_{lang}_{driver}"));
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "name": "empty_opt",
                    "params": [],
                    "returns": rows_return(json!({}), Some("optional"))
                },
                {
                    "name": "empty_one",
                    "params": [],
                    "returns": rows_return(json!({}), Some("one"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, lang, dialect, driver, &[]);
        let ctx = format!("{lang}/{dialect}/{driver}");

        if dialect == "postgres" {
            assert!(
                code.contains("SELECT 1 AS \\\"__empty\\\"")
                    || code.contains("SELECT 1 AS \"__empty\""),
                "{ctx} missing empty-row projection:\n{code}"
            );
        }

        match lang {
            "rust" => {
                assert!(code.contains("Result<Option<EmptyOptRow>, Error>"), "{ctx}:\n{code}");
                assert!(code.contains("Result<EmptyOneRow, Error>"), "{ctx}:\n{code}");
                assert!(code.contains("EmptyOptRow {"), "{ctx}:\n{code}");
                assert!(code.contains("EmptyOneRow {"), "{ctx}:\n{code}");
                assert!(code.contains("Ok(__out.into_iter().next())"), "{ctx}:\n{code}");
                assert!(code.contains("Error::Decode("), "{ctx}:\n{code}");
            }
            "go" => {
                assert!(code.contains("type EmptyOptRow struct"), "{ctx}:\n{code}");
                assert!(code.contains("type EmptyOneRow struct"), "{ctx}:\n{code}");
                assert!(code.contains("*EmptyOptRow"), "{ctx}:\n{code}");
                assert!(code.contains("EmptyOneRow, err error"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("rows.Scan(&dummy)"), "{ctx}:\n{code}");
                    assert!(code.contains("return zero, err"), "{ctx}:\n{code}");
                }
                assert!(code.contains("return &out[0], nil"), "{ctx}:\n{code}");
                assert!(code.contains("fmt.Errorf("), "{ctx}:\n{code}");
            }
            "python" => {
                assert!(code.contains("-> EmptyOptRow | None:"), "{ctx}:\n{code}");
                assert!(code.contains("-> EmptyOneRow:"), "{ctx}:\n{code}");
                assert!(code.contains("_rpcql_out = [EmptyOptRow() for _ in"), "{ctx}:\n{code}");
                assert!(code.contains("_rpcql_out = [EmptyOneRow() for _ in"), "{ctx}:\n{code}");
                assert!(code.contains("return _rpcql_out[0] if _rpcql_out else None"), "{ctx}:\n{code}");
                assert!(code.contains("raise ValueError("), "{ctx}:\n{code}");
                check_python_syntax(&code, &ctx);
            }
            "java" => {
                assert!(code.contains("public record EmptyOptRow()"), "{ctx}:\n{code}");
                assert!(code.contains("public record EmptyOneRow()"), "{ctx}:\n{code}");
                assert!(code.contains("public EmptyOptRow emptyOpt()"), "{ctx}:\n{code}");
                assert!(code.contains("public EmptyOneRow emptyOne()"), "{ctx}:\n{code}");
                assert!(code.contains("new EmptyOptRow()"), "{ctx}:\n{code}");
                assert!(code.contains("new EmptyOneRow()"), "{ctx}:\n{code}");
            }
            "kotlin" => {
                assert!(code.contains("class EmptyOptRow"), "{ctx}:\n{code}");
                assert!(code.contains("class EmptyOneRow"), "{ctx}:\n{code}");
                assert!(!code.contains("data class EmptyOptRow"), "{ctx}:\n{code}");
                assert!(!code.contains("data class EmptyOneRow"), "{ctx}:\n{code}");
                assert!(code.contains("fun emptyOpt(): EmptyOptRow?"), "{ctx}:\n{code}");
                assert!(code.contains("fun emptyOne(): EmptyOneRow"), "{ctx}:\n{code}");
            }
            "typescript" => {
                if dialect == "postgres" {
                    assert!(code.contains("Promise<EmptyOptRow | null>"), "{ctx}:\n{code}");
                    assert!(code.contains("Promise<EmptyOneRow>"), "{ctx}:\n{code}");
                    assert!(code.contains("(): EmptyOptRow => ({})"), "{ctx}:\n{code}");
                    assert!(code.contains("(): EmptyOneRow => ({})"), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("emptyOpt(): EmptyOptRow | null"), "{ctx}:\n{code}");
                    assert!(code.contains("emptyOne(): EmptyOneRow"), "{ctx}:\n{code}");
                }
                assert!(code.contains("return _rpcqlRows[0] ?? null;"), "{ctx}:\n{code}");
                assert!(code.contains("throw new Error("), "{ctx}:\n{code}");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn cardinality_named_params_and_shadowing_safety() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("shadow_{lang}_{driver}"));
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "name": "pick_opt",
                    "params": [
                        { "name": "zero", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "out", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "rows", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "row", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "err", "type": { "kind": "scalar", "name": "int" } }
                    ],
                    "returns": rows_return(id_fields(), Some("optional"))
                },
                {
                    "name": "pick_one",
                    "params": [
                        { "name": "zero", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "out", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "rows", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "row", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "err", "type": { "kind": "scalar", "name": "int" } }
                    ],
                    "returns": rows_return(id_fields(), Some("one"))
                },
                {
                    "name": "pick_one_underscore_zero",
                    "params": [
                        { "name": "_zero", "type": { "kind": "scalar", "name": "int" } }
                    ],
                    "returns": rows_return(id_fields(), Some("one"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, lang, dialect, driver, &[]);
        let ctx = format!("{lang}/{dialect}/{driver}");

        match lang {
            "rust" => {
                assert!(
                    code.contains("zero: i64, out: &str, rows: &str, row: &str, err: i64")
                        || code.contains("zero: i64, out: String, rows: String, row: String, err: i64"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("let mut __out = Vec::with_capacity(__rows.len());"), "{ctx}:\n{code}");
                assert!(code.contains("for __row in __rows"), "{ctx}:\n{code}");
                assert!(!code.contains("let mut out ="), "{ctx}:\n{code}");
            }
            "go" => {
                assert!(
                    code.contains("zero_ int64, out_ string, rows_ string, row_ string, err_ int64"),
                    "{ctx}:\n{code}"
                );
                if dialect == "postgres" {
                    assert!(
                        code.contains("func (c *Client) PickOpt(ctx context.Context, zero_ int64, out_ string, rows_ string, row_ string, err_ int64) (zero *PickOptRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) PickOne(ctx context.Context, zero_ int64, out_ string, rows_ string, row_ string, err_ int64) (zero PickOneRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                } else {
                    assert!(
                        code.contains("func (c *Client) PickOpt(zero_ int64, out_ string, rows_ string, row_ string, err_ int64) (*PickOptRow, error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) PickOne(zero_ int64, out_ string, rows_ string, row_ string, err_ int64) (_zero PickOneRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("func (c *Client) PickOneUnderscoreZero(zero_ int64) (_zero PickOneUnderscoreZeroRow, err error)"),
                        "{ctx}:\n{code}"
                    );
                }
            }
            "python" => {
                assert!(
                    code.contains("zero: int, out: str, rows: str, row: str, err: int"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("_rpcql_out = ["), "{ctx}:\n{code}");
                check_python_syntax(&code, &ctx);
            }
            "java" => {
                assert!(
                    code.contains("long zero, String out, String rows, String row, long err"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("_rpcqlOut"), "{ctx}:\n{code}");
            }
            "kotlin" => {
                assert!(
                    code.contains("zero: Long, out: String, rows: String, row: String, err: Long"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("_rpcqlOut"), "{ctx}:\n{code}");
            }
            "typescript" => {
                assert!(
                    code.contains("zero: number, out: string, rows: string, row: string, err: number"),
                    "{ctx}:\n{code}"
                );
                assert!(code.contains("const _rpcqlRows ="), "{ctx}:\n{code}");
                assert!(code.contains("const _rpcqlFirst = _rpcqlRows[0];"), "{ctx}:\n{code}");
                assert!(!code.contains("const rows ="), "{ctx}:\n{code}");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn cardinality_binary_and_bigint_columns() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("bin_{lang}_{driver}"));
        let bin_scalar = if dialect == "postgres" { "bytea" } else { "blob" };
        let fields = json!({
            "id": { "kind": "scalar", "name": "int" },
            "payload": { "kind": "scalar", "name": bin_scalar },
            "opt_payload": { "kind": "maybe", "inner": { "kind": "scalar", "name": bin_scalar } }
        });
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "name": "put_many",
                    "params": [{ "name": "payload", "type": { "kind": "scalar", "name": bin_scalar } }],
                    "returns": rows_return(fields.clone(), Some("many"))
                },
                {
                    "name": "put_opt",
                    "params": [{ "name": "payload", "type": { "kind": "scalar", "name": bin_scalar } }],
                    "returns": rows_return(fields.clone(), Some("optional"))
                },
                {
                    "name": "put_one",
                    "params": [{ "name": "payload", "type": { "kind": "scalar", "name": bin_scalar } }],
                    "returns": rows_return(fields, Some("one"))
                },
                {
                    "name": "plain_one",
                    "params": [],
                    "returns": rows_return(json!({ "name": { "kind": "scalar", "name": "text" } }), Some("one"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, lang, dialect, driver, &[]);
        let ctx = format!("{lang}/{dialect}/{driver}");

        match lang {
            "rust" => {
                assert!(code.contains("pub payload: Vec<u8>"), "{ctx}:\n{code}");
                assert!(code.contains("pub opt_payload: Option<Vec<u8>>"), "{ctx}:\n{code}");
                assert!(code.contains("pub id: i64"), "{ctx}:\n{code}");
                if dialect == "sqlite" {
                    assert!(code.contains("SqliteScalar::Blob(__v)"), "{ctx}:\n{code}");
                }
            }
            "go" => {
                assert!(code.contains("Payload []byte"), "{ctx}:\n{code}");
                assert!(code.contains("Id int64"), "{ctx}:\n{code}");
            }
            "python" => {
                assert!(code.contains("payload: bytes"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("bytes(_rpcql_row["), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("_base64.b64decode("), "{ctx}:\n{code}");
                }
                check_python_syntax(&code, &ctx);
            }
            "java" => {
                assert!(code.contains("byte[] payload"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("_rpcqlRs.getBytes("), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("decodeBase64("), "{ctx}:\n{code}");
                }
            }
            "kotlin" => {
                assert!(code.contains("val payload: ByteArray"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("_rpcqlRs.getBytes("), "{ctx}:\n{code}");
                } else {
                    assert!(code.contains("Base64.getDecoder().decode("), "{ctx}:\n{code}");
                    assert!(code.contains("decodeBase64Nullable("), "{ctx}:\n{code}");
                }
            }
            "typescript" => {
                assert!(code.contains("readonly payload: Uint8Array;"), "{ctx}:\n{code}");
                if dialect == "postgres" {
                    assert!(code.contains("as Uint8Array"), "{ctx}:\n{code}");
                    assert!(code.contains("Number(_rpcqlRow[\"id\"])"), "{ctx}:\n{code}");
                } else {
                    assert!(
                        code.contains("const _rpcqlRows = (JSON.parse(_rpcqlRaw) as Record<string, unknown>[]).map((_rpcqlRow): PutOptRow => ({"),
                        "{ctx}:\n{code}"
                    );
                    assert!(
                        code.contains("const _rpcqlRows = (JSON.parse(_rpcqlRaw) as Record<string, unknown>[]).map((_rpcqlRow): PutOneRow => ({"),
                        "{ctx}:\n{code}"
                    );
                    assert!(code.contains("_rpcqlDecodeBase64(_rpcqlRow[\"payload\"] as string)"), "{ctx}:\n{code}");
                    assert!(code.contains("const _rpcqlRows = JSON.parse(_rpcqlRaw) as PlainOneRow[];"), "{ctx}:\n{code}");
                }
            }
            _ => unreachable!(),
        }
    }

    // TypeScript `int = "bigint"` triggers `needs_map` in SQLite even without `blob`,
    // and emits `BigInt(...)` coercion in Postgres.
    let dir = TempDir::new("ts_bigint");
    let cfg = dir.write(
        "rpcql-gen.toml",
        "[typescript.sqlite.types]\nint = \"bigint\"\n\n[typescript.postgres.types]\nint = \"bigint\"\n",
    );
    let cfg_args = ["--config", cfg.to_str().unwrap()];
    for (dialect, driver) in [("sqlite", "rpcql-sqlite"), ("postgres", "pg")] {
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "name": "next_opt",
                    "params": [],
                    "returns": rows_return(json!({ "id": { "kind": "scalar", "name": "int" } }), Some("optional"))
                },
                {
                    "name": "next_one",
                    "params": [],
                    "returns": rows_return(json!({ "id": { "kind": "scalar", "name": "int" } }), Some("one"))
                }
            ]
        });
        let code = run_gen_ok(&dir, &iface, "typescript", dialect, driver, &cfg_args);
        assert!(code.contains("readonly id: bigint;"), "{dialect}:\n{code}");
        assert!(code.contains("BigInt(_rpcqlRow[\"id\"]"), "{dialect}:\n{code}");
        if dialect == "sqlite" {
            assert!(
                code.contains("(JSON.parse(_rpcqlRaw) as Record<string, unknown>[]).map((_rpcqlRow): NextOptRow => ({"),
                "{code}"
            );
            assert!(
                code.contains("(JSON.parse(_rpcqlRaw) as Record<string, unknown>[]).map((_rpcqlRow): NextOneRow => ({"),
                "{code}"
            );
        }
    }
}

#[test]
fn cardinality_conditional_imports_and_error_variants() {
    let without_one_cases: [(&str, bool, Value); 5] = [
        ("count_only", true, json!([{ "name": "m", "params": [], "returns": { "kind": "count" } }])),
        ("many_only", false, json!([{ "name": "m", "params": [], "returns": rows_return(id_fields(), Some("many")) }])),
        ("opt_only", false, json!([{ "name": "m", "params": [], "returns": rows_return(id_fields(), Some("optional")) }])),
        (
            "many_and_opt",
            false,
            json!([
                { "name": "mm", "params": [], "returns": rows_return(id_fields(), Some("many")) },
                { "name": "mo", "params": [], "returns": rows_return(id_fields(), Some("optional")) }
            ]),
        ),
        (
            "combined_no_one",
            true,
            json!([
                { "name": "mc", "params": [], "returns": { "kind": "count" } },
                { "name": "mm", "params": [], "returns": rows_return(id_fields(), Some("many")) },
                { "name": "mo", "params": [], "returns": rows_return(id_fields(), Some("optional")) }
            ]),
        ),
    ];

    for (label, has_count, mods) in without_one_cases {
        let dir = TempDir::new(&format!("cond_off_{label}"));
        let pg_iface = json!({
            "format_version": 0,
            "dialect": "postgres",
            "content_hash": CONTENT_HASH,
            "modifications": mods
        });
        let sq_iface = json!({
            "format_version": 0,
            "dialect": "sqlite",
            "content_hash": CONTENT_HASH,
            "modifications": mods
        });

        for driver in ["tokio-postgres", "postgres", "sqlx"] {
            let rs = run_gen_ok(&dir, &pg_iface, "rust", "postgres", driver, &[]);
            assert!(!rs.contains("Decode("), "{label}/rust/{driver} leaked Error::Decode:\n{rs}");
            assert!(!rs.contains("rpcql decode error"), "{label}/rust/{driver}:\n{rs}");
        }
        for driver in ["pgx", "database-sql"] {
            let go = run_gen_ok(&dir, &pg_iface, "go", "postgres", driver, &[]);
            assert!(!go.contains("\"fmt\""), "{label}/go/postgres/{driver} leaked fmt:\n{go}");
        }
        let go_sq = run_gen_ok(&dir, &sq_iface, "go", "sqlite", "rpcql-sqlite", &[]);
        assert!(!go_sq.contains("\"fmt\""), "{label}/go/sqlite leaked fmt:\n{go_sq}");

        let kt = run_gen_ok(&dir, &pg_iface, "kotlin", "postgres", "jdbc", &[]);
        if has_count {
            // Kotlin Postgres `count` modifies legitimately throw `SQLException` when no row is returned.
            assert!(kt.contains("import java.sql.SQLException"), "{label}/kotlin/postgres missing SQLException for count:\n{kt}");
        } else {
            assert!(!kt.contains("java.sql.SQLException"), "{label}/kotlin/postgres leaked SQLException:\n{kt}");
        }
    }

    let dir = TempDir::new("cond_on");
    let one_mods = json!([
        { "name": "m_one", "params": [], "returns": rows_return(id_fields(), Some("one")) }
    ]);
    let pg_one = json!({
        "format_version": 0,
        "dialect": "postgres",
        "content_hash": CONTENT_HASH,
        "modifications": one_mods
    });
    let sq_one = json!({
        "format_version": 0,
        "dialect": "sqlite",
        "content_hash": CONTENT_HASH,
        "modifications": one_mods
    });

    for driver in ["tokio-postgres", "postgres", "sqlx"] {
        let rs = run_gen_ok(&dir, &pg_one, "rust", "postgres", driver, &[]);
        assert!(rs.contains("Decode(String),"), "rust/{driver} missing Error::Decode:\n{rs}");
        assert!(rs.contains("Self::Decode(msg) =>"), "rust/{driver} missing Display arm:\n{rs}");
    }
    for driver in ["pgx", "database-sql"] {
        let go = run_gen_ok(&dir, &pg_one, "go", "postgres", driver, &[]);
        assert!(go.contains("\"fmt\""), "go/postgres/{driver} missing fmt:\n{go}");
    }
    let go_sq = run_gen_ok(&dir, &sq_one, "go", "sqlite", "rpcql-sqlite", &[]);
    assert!(go_sq.contains("\"fmt\""), "go/sqlite missing fmt:\n{go_sq}");

    let kt_pg = run_gen_ok(&dir, &pg_one, "kotlin", "postgres", "jdbc", &[]);
    assert!(kt_pg.contains("import java.sql.SQLException"), "kotlin/postgres missing import:\n{kt_pg}");
    let kt_sq = run_gen_ok(&dir, &sq_one, "kotlin", "sqlite", "rpcql-sqlite", &[]);
    assert!(!kt_sq.contains("SQLException"), "kotlin/sqlite should use error(), not SQLException:\n{kt_sq}");
    assert!(kt_sq.contains("error("), "kotlin/sqlite missing error():\n{kt_sq}");
}

#[test]
fn cardinality_many_omitted_matches_explicit_byte_for_byte() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("det_{lang}_{driver}"));
        let bin_scalar = if dialect == "postgres" { "bytea" } else { "blob" };
        let make_iface = |card: Option<&str>| {
            json!({
                "format_version": 0,
                "dialect": dialect,
                "content_hash": CONTENT_HASH,
                "modifications": [
                    {
                        "name": "plain",
                        "params": [{ "name": "k", "type": { "kind": "scalar", "name": "int" } }],
                        "returns": rows_return(id_fields(), card)
                    },
                    {
                        "name": "binary",
                        "params": [],
                        "returns": rows_return(json!({ "data": { "kind": "scalar", "name": bin_scalar } }), card)
                    },
                    {
                        "name": "empty",
                        "params": [],
                        "returns": rows_return(json!({}), card)
                    }
                ]
            })
        };

        let omitted = run_gen_ok(&dir, &make_iface(None), lang, dialect, driver, &[]);
        let explicit = run_gen_ok(&dir, &make_iface(Some("many")), lang, dialect, driver, &[]);
        let explicit_again = run_gen_ok(&dir, &make_iface(Some("many")), lang, dialect, driver, &[]);
        assert_eq!(
            omitted, explicit,
            "{lang}/{dialect}/{driver}: omitted cardinality differed from explicit `many`"
        );
        assert_eq!(
            explicit, explicit_again,
            "{lang}/{dialect}/{driver}: output is not deterministic"
        );
    }
}

#[test]
fn cardinality_mysql_and_mariadb_reject_all_rows_cardinalities() {
    for dialect in ["mysql", "mariadb"] {
        for cardinality in [None, Some("many"), Some("optional"), Some("one")] {
            let dir = TempDir::new(&format!(
                "rej_{dialect}_{}",
                cardinality.unwrap_or("default")
            ));
            let iface = json!({
                "format_version": 0,
                "dialect": dialect,
                "content_hash": CONTENT_HASH,
                "modifications": [
                    {
                        "name": "ins",
                        "params": [],
                        "returns": rows_return(id_fields(), cardinality)
                    }
                ]
            });
            for lang in ALL_LANGS {
                let out = run_gen(&dir, &iface, lang, dialect, None, &[]);
                assert!(
                    !out.status.success(),
                    "{dialect}/{cardinality:?}/{lang} unexpectedly accepted returning rows"
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    !stderr.trim().is_empty(),
                    "{dialect}/{cardinality:?}/{lang} failed without diagnostic message"
                );
            }
        }
    }
}

#[test]
fn cardinality_multi_module_billing_qualified_names() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("mm_{lang}_{driver}"));
        let out_dir = dir.0.join("out");
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "modifications": [
                {
                    "module": ["billing"],
                    "name": "charge_opt",
                    "params": [{ "name": "amount", "type": { "kind": "scalar", "name": "int" } }],
                    "returns": rows_return(id_fields(), Some("optional"))
                },
                {
                    "module": ["billing"],
                    "name": "charge_one",
                    "params": [{ "name": "amount", "type": { "kind": "scalar", "name": "int" } }],
                    "returns": rows_return(id_fields(), Some("one"))
                }
            ]
        });

        let mut extra = vec!["--out-dir", out_dir.to_str().unwrap()];
        if lang == "go" {
            extra.extend(["--go-import-prefix", "example.com/app/gen"]);
        }
        run_gen_ok(&dir, &iface, lang, dialect, driver, &extra);

        let file_path = out_dir.join(multi_module_file(lang));
        let code = fs::read_to_string(&file_path).unwrap_or_else(|e| {
            panic!("{lang}/{dialect}/{driver}: failed reading {}: {e}", file_path.display())
        });
        let ctx = format!("{lang}/{dialect}/{driver}");

        if dialect == "postgres" {
            assert!(code.contains("billing__charge_opt"), "{ctx}:\n{code}");
            assert!(code.contains("billing__charge_one"), "{ctx}:\n{code}");
        } else {
            assert!(code.contains("\"billing::charge_opt\""), "{ctx}:\n{code}");
            assert!(code.contains("\"billing::charge_one\""), "{ctx}:\n{code}");
        }

        assert!(code.contains("expected exactly 1 row"), "{ctx}:\n{code}");
        assert!(
            code.contains("billing::charge_one") || code.contains("charge_one"),
            "{ctx} error message missing modify name:\n{code}"
        );

        match lang {
            "rust" => {
                assert!(code.contains("Result<Option<ChargeOptRow>, Error>"), "{ctx}:\n{code}");
                assert!(code.contains("Result<ChargeOneRow, Error>"), "{ctx}:\n{code}");
            }
            "go" => {
                assert!(code.contains("*ChargeOptRow"), "{ctx}:\n{code}");
                assert!(code.contains("ChargeOneRow, err error"), "{ctx}:\n{code}");
            }
            "python" => {
                assert!(code.contains("ChargeOptRow | None:"), "{ctx}:\n{code}");
                assert!(code.contains("-> ChargeOneRow:"), "{ctx}:\n{code}");
                check_python_syntax(&code, &format!("{ctx}/billing.py"));
                let init = fs::read_to_string(out_dir.join("__init__.py")).unwrap();
                check_python_syntax(&init, &format!("{ctx}/__init__.py"));
            }
            "java" => {
                assert!(code.contains("public ChargeOptRow chargeOpt("), "{ctx}:\n{code}");
                assert!(code.contains("public ChargeOneRow chargeOne("), "{ctx}:\n{code}");
            }
            "kotlin" => {
                assert!(code.contains("fun chargeOpt(amount: Long): ChargeOptRow?"), "{ctx}:\n{code}");
                assert!(code.contains("fun chargeOne(amount: Long): ChargeOneRow"), "{ctx}:\n{code}");
            }
            "typescript" => {
                assert!(code.contains("ChargeOptRow | null"), "{ctx}:\n{code}");
                assert!(code.contains("ChargeOneRow"), "{ctx}:\n{code}");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn raw_keyword_identifiers_no_double_prefix_and_rust_escaping() {
    for (lang, dialect, driver) in ALL_TARGETS {
        let dir = TempDir::new(&format!("kw_{lang}_{driver}"));
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "structs": [
                {
                    "name": "type",
                    "type_params": ["type"],
                    "fields": [
                        { "name": "type", "type": { "kind": "type_param", "name": "type" } },
                        { "name": "match", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "in", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "mod", "type": { "kind": "scalar", "name": "bool" } },
                        { "name": "rel", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "query", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "modify", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "schema", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "suite", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "typeof", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "unknown", "type": { "kind": "scalar", "name": "int" } }
                    ]
                },
                {
                    "name": "unknown",
                    "fields": [
                        { "name": "rel", "type": { "kind": "scalar", "name": "int" } }
                    ]
                }
            ],
            "enums": [
                {
                    "name": "Choice",
                    "type_params": ["match"],
                    "variants": [
                        { "name": "type", "kind": "tuple", "fields": [{ "kind": "type_param", "name": "match" }] },
                        { "name": "in", "kind": "struct", "fields": [{ "name": "mod", "type": { "kind": "type_param", "name": "match" } }] }
                    ]
                }
            ],
            "queries": [
                {
                    "name": "match",
                    "params": [
                        { "name": "type", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "in", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "mod", "type": { "kind": "scalar", "name": "bool" } },
                        { "name": "typeof", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "unknown", "type": { "kind": "scalar", "name": "int" } }
                    ],
                    "returns": {
                        "fields": {
                            "type": { "kind": "scalar", "name": "int" },
                            "rel": { "kind": "scalar", "name": "text" },
                            "query": { "kind": "scalar", "name": "int" },
                            "modify": { "kind": "scalar", "name": "int" },
                            "schema": { "kind": "scalar", "name": "int" },
                            "suite": { "kind": "scalar", "name": "int" }
                        }
                    }
                }
            ],
            "modifications": [
                {
                    "name": "type",
                    "params": [
                        { "name": "match", "type": { "kind": "scalar", "name": "int" } },
                        { "name": "in", "type": { "kind": "scalar", "name": "text" } },
                        { "name": "mod", "type": { "kind": "scalar", "name": "bool" } },
                        { "name": "boxed", "type": { "kind": "struct", "name": "type", "args": [{ "kind": "scalar", "name": "int" }] } },
                        { "name": "choice", "type": { "kind": "enum", "name": "Choice", "args": [{ "kind": "scalar", "name": "text" }] } }
                    ],
                    "returns": rows_return(
                        json!({
                            "type": { "kind": "scalar", "name": "int" },
                            "match": { "kind": "scalar", "name": "text" },
                            "in": { "kind": "scalar", "name": "bool" },
                            "mod": { "kind": "scalar", "name": "int" },
                            "typeof": { "kind": "scalar", "name": "int" },
                            "unknown": { "kind": "scalar", "name": "int" }
                        }),
                        Some("one")
                    )
                },
                {
                    "name": "mod",
                    "params": [],
                    "returns": rows_return(json!({ "in": { "kind": "scalar", "name": "int" } }), Some("optional"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, lang, dialect, driver, &[]);
        let ctx = format!("{lang}/{dialect}/{driver}");

        assert!(!code.contains("r#r#"), "{ctx} emitted double-prefixed raw ident:\n{code}");

        if lang == "rust" {
            assert!(code.contains("pub struct r#type<r#type>"), "{ctx}:\n{code}");
            assert!(code.contains("pub r#type: r#type,"), "{ctx}:\n{code}");
            assert!(code.contains("pub r#match: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub r#in: String,"), "{ctx}:\n{code}");
            assert!(code.contains("pub r#mod: bool,"), "{ctx}:\n{code}");
            assert!(code.contains("pub r#typeof: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub enum Choice<r#match>"), "{ctx}:\n{code}");
            assert!(code.contains("fn r#match("), "{ctx}:\n{code}");
            assert!(code.contains("fn r#type("), "{ctx}:\n{code}");
            assert!(code.contains("fn r#mod("), "{ctx}:\n{code}");
            assert!(code.contains("pub rel: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub query: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub modify: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub schema: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub suite: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub unknown: i64,"), "{ctx}:\n{code}");
            assert!(code.contains("pub struct unknown"), "{ctx}:\n{code}");
            assert!(!code.contains("r#rel"), "{ctx}:\n{code}");
            assert!(!code.contains("r#unknown"), "{ctx}:\n{code}");
            if dialect == "sqlite" {
                assert!(
                    code.contains("fn __rpcql_encode_struct_type<r#type,"),
                    "{ctx}:\n{code}"
                );
                assert!(
                    code.contains("fn __rpcql_encode_enum_Choice<r#match,"),
                    "{ctx}:\n{code}"
                );
            }
        } else {
            assert!(!code.contains("r#"), "{ctx} leaked Rust raw ident prefix:\n{code}");
            if lang == "go" {
                assert!(code.contains("type Type[type_ any] struct"), "{ctx}:\n{code}");
                assert!(code.contains("Type type_ `json:\"type\"`"), "{ctx}:\n{code}");
            }
        }

        if lang == "python" {
            check_python_syntax(&code, &ctx);
        }
    }
}

#[test]
fn raw_keyword_identifiers_unrawable_rust_keywords() {
    for (dialect, driver) in [
        ("postgres", "tokio-postgres"),
        ("postgres", "postgres"),
        ("postgres", "sqlx"),
        ("sqlite", "rusqlite"),
    ] {
        let dir = TempDir::new(&format!("unraw_{driver}"));
        let iface = json!({
            "format_version": 0,
            "dialect": dialect,
            "content_hash": CONTENT_HASH,
            "structs": [
                {
                    "name": "Self",
                    "type_params": ["self", "Self", "crate", "super"],
                    "fields": [
                        { "name": "self", "type": { "kind": "type_param", "name": "self" } },
                        { "name": "Self", "type": { "kind": "type_param", "name": "Self" } },
                        { "name": "crate", "type": { "kind": "type_param", "name": "crate" } },
                        { "name": "super", "type": { "kind": "type_param", "name": "super" } }
                    ]
                }
            ],
            "queries": [
                {
                    "name": "super",
                    "params": [
                        { "name": "crate", "type": { "kind": "scalar", "name": "int" } }
                    ],
                    "returns": {
                        "fields": {
                            "self": { "kind": "scalar", "name": "int" },
                            "super": { "kind": "scalar", "name": "text" }
                        }
                    }
                }
            ],
            "modifications": [
                {
                    "name": "self",
                    "params": [
                        {
                            "name": "v",
                            "type": {
                                "kind": "struct",
                                "name": "Self",
                                "args": [
                                    { "kind": "scalar", "name": "int" },
                                    { "kind": "scalar", "name": "int" },
                                    { "kind": "scalar", "name": "int" },
                                    { "kind": "scalar", "name": "int" }
                                ]
                            }
                        }
                    ],
                    "returns": rows_return(json!({ "crate": { "kind": "scalar", "name": "int" } }), Some("one"))
                }
            ]
        });

        let code = run_gen_ok(&dir, &iface, "rust", dialect, driver, &[]);
        for forbidden in ["r#self", "r#Self", "r#crate", "r#super", "r#r#"] {
            assert!(
                !code.contains(forbidden),
                "rust/{driver} emitted forbidden identifier `{forbidden}`:\n{code}"
            );
        }
        assert!(
            code.contains("pub struct Self_<self_, Self_, crate_, super_>"),
            "rust/{driver}:\n{code}"
        );
        assert!(code.contains("pub self_: self_,"), "rust/{driver}:\n{code}");
        assert!(code.contains("pub crate_: crate_,"), "rust/{driver}:\n{code}");
        assert!(code.contains("pub super_: super_,"), "rust/{driver}:\n{code}");
        assert!(code.contains("fn self_("), "rust/{driver}:\n{code}");
        assert!(code.contains("fn super_("), "rust/{driver}:\n{code}");
        if dialect == "sqlite" {
            assert!(
                code.contains("fn __rpcql_encode_struct_Self<self_,"),
                "rust/{driver}:\n{code}"
            );
        }
    }
}

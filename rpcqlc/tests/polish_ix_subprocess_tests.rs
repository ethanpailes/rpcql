#![cfg(unix)]

use rpcql_compiler::{MemoryModuleLoader, NoopModuleLoader, compile_for_tests, compile_with_loader};
use rpcql_core::{
    BACKEND_PROTOCOL_VERSION, Backend, BinOp, Capabilities, Catalog, CompiledModule, Dialect,
    EmittedArtifact, ExplainRequest, FORMAT_VERSION, InterfaceSchema, ModPlan, ParamShape,
    RowCardinality, ScalarType, SqlQuery, SubprocessBackend, TableSchema, TestCaseOutcome,
    TestSummary, Type, UnOp, load_catalog_from_ddl_files,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_mysql::{MariadbDialect, MysqlDialect};
use rpcql_pg::PgDialect;
use rpcql_sqlite::{SqliteDialect, SqliteRuntime, SqliteScalar};
use serde_json::{Value as JsonValue, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
// Prevents ETXTBSY (os error 26) when one test thread holds an executable open for writing
// while another test thread forks a subprocess.
static EXEC_RW_LOCK: RwLock<()> = RwLock::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcqlc_ix_subproc_{label}_{}_{n}",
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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_executable(path: &Path, content: &str) {
    let _guard = EXEC_RW_LOCK.write().unwrap_or_else(|e| e.into_inner());
    write_file(path, content);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn spawn_backend(dialect: &str, executable: &Path) -> Result<SubprocessBackend, String> {
    for _ in 0..10 {
        let res = {
            let _guard = EXEC_RW_LOCK.read().unwrap_or_else(|e| e.into_inner());
            SubprocessBackend::spawn(dialect, executable)
        };
        match res {
            Err(ref e) if e.contains("Text file busy") => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => return other,
        }
    }
    let _guard = EXEC_RW_LOCK.read().unwrap_or_else(|e| e.into_inner());
    SubprocessBackend::spawn(dialect, executable)
}

fn rpcqlc_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcqlc"))
}

fn sibling_rpcql_bin() -> Option<PathBuf> {
    let bin = rpcqlc_bin().with_file_name(format!("rpcql{}", std::env::consts::EXE_SUFFIX));
    bin.is_file().then_some(bin)
}

fn assert_pid_reaped(pid: u32) {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    // ChildPipe::drop calls child.wait(), so the PID entry should already be gone or not a zombie.
    if let Ok(status) = fs::read_to_string(proc_dir.join("status")) {
        let is_zombie = status.lines().any(|l| l.starts_with("State:\tZ"));
        panic!("expected child pid {pid} to be reaped (zombie={is_zombie}); status:\n{status}");
    }
}

fn read_jsonl_log(path: &Path) -> Vec<JsonValue> {
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn dialect_info_json(dialect: &dyn Dialect) -> JsonValue {
    let scalar_types: Vec<JsonValue> = dialect
        .scalar_types()
        .into_iter()
        .map(|name| {
            let ty = ScalarType::new(name);
            json!({
                "name": name,
                "numeric": dialect.is_numeric(&ty),
                "orderable": dialect.is_orderable(&ty),
                "equatable": dialect.is_equatable(&ty),
            })
        })
        .collect();

    let mut avg_return_types = serde_json::Map::new();
    for name in dialect.scalar_types() {
        let ty = ScalarType::new(name);
        if let Some(ret) = dialect.avg_return_type(&ty) {
            avg_return_types.insert(name.to_string(), JsonValue::String(ret.as_str().to_string()));
        }
    }

    let scalar_fns: Vec<JsonValue> = dialect
        .scalar_fns()
        .into_iter()
        .map(|(name, sig)| {
            json!({
                "name": name,
                "sig": sig,
            })
        })
        .collect();

    json!({
        "protocol_version": BACKEND_PROTOCOL_VERSION,
        "name": dialect.name(),
        "scalar_types": scalar_types,
        "int_literal_type": dialect.int_literal_type().as_str(),
        "float_literal_type": dialect.float_literal_type().as_str(),
        "string_literal_type": dialect.string_literal_type().as_str(),
        "avg_return_types": avg_return_types,
        "scalar_fns": scalar_fns,
        "agg_fns": [],
        "capabilities": dialect.capabilities(),
    })
}

fn can_cast_map_json(dialect: &dyn Dialect) -> JsonValue {
    let mut entries = serde_json::Map::new();
    for from in dialect.scalar_types() {
        let tf = ScalarType::new(from);
        for to in dialect.scalar_types() {
            let tt = ScalarType::new(to);
            entries.insert(format!("{from}->{to}"), JsonValue::Bool(dialect.can_cast(&tf, &tt)));
        }
    }
    json!({ "__map__": true, "entries": entries })
}

fn minimal_info_json(name: &str) -> JsonValue {
    json!({
        "protocol_version": BACKEND_PROTOCOL_VERSION,
        "name": name,
        "scalar_types": [
            {"name": "bool", "numeric": false, "orderable": true, "equatable": true},
            {"name": "int", "numeric": true, "orderable": true, "equatable": true},
            {"name": "text", "numeric": false, "orderable": true, "equatable": true},
        ],
        "int_literal_type": "int",
        "float_literal_type": "int",
        "string_literal_type": "text",
        "scalar_fns": [],
        "agg_fns": [],
        "capabilities": Capabilities::default(),
    })
}

fn simple_items_catalog() -> Catalog {
    let mut cat = Catalog::new();
    let mut cols = BTreeMap::new();
    cols.insert("id".to_string(), Type::int());
    cols.insert("title".to_string(), Type::scalar("text"));
    cat.add_table(TableSchema::new("items", cols));
    cat
}

/// Writes a Python JSONL backend driver driven by a fixture map (`method -> result JSON`).
/// Every incoming request is appended as JSONL to `log_path` (with the driver's PID).
/// If `pid_path` is provided, the driver writes its PID immediately on startup.
fn write_fixture_driver(
    dir: &Path,
    name: &str,
    responses: JsonValue,
    log_path: Option<&Path>,
    pid_path: Option<&Path>,
) -> PathBuf {
    let fixture_path = dir.join(format!("{name}.fixture.json"));
    write_file(&fixture_path, &serde_json::to_string(&responses).unwrap());

    let driver_path = dir.join(name);
    let log_lit = log_path
        .map(|p| serde_json::to_string(&p.to_string_lossy()).unwrap())
        .unwrap_or_else(|| "None".to_string());
    let pid_lit = pid_path
        .map(|p| serde_json::to_string(&p.to_string_lossy()).unwrap())
        .unwrap_or_else(|| "None".to_string());
    let fixture_lit = serde_json::to_string(&fixture_path.to_string_lossy()).unwrap();

    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

FIXTURE_PATH = {fixture_lit}
LOG_PATH = {log_lit}
PID_PATH = {pid_lit}

if PID_PATH is not None:
    with open(PID_PATH, "w", encoding="utf-8") as f:
        f.write(str(os.getpid()))
        f.flush()

with open(FIXTURE_PATH, "r", encoding="utf-8") as f:
    responses = json.load(f)

for raw in sys.stdin:
    raw = raw.rstrip("\n")
    if not raw:
        continue
    req = json.loads(raw)
    req_id = req["id"]
    method = req["method"]
    params = req.get("params")
    if LOG_PATH is not None:
        with open(LOG_PATH, "a", encoding="utf-8") as lf:
            lf.write(json.dumps({{"id": req_id, "method": method, "params": params, "pid": os.getpid()}}) + "\n")
            lf.flush()
    if method == "shutdown":
        sys.stdout.write(json.dumps({{"id": req_id, "ok": True, "result": {{}}}}) + "\n")
        sys.stdout.flush()
        break
    if method in responses:
        entry = responses[method]
        if isinstance(entry, dict) and entry.get("__queue__") is True:
            items = entry["items"]
            if items:
                item = items.pop(0)
            else:
                item = {{"__error__": f"queue exhausted for {{method}}"}}
        elif isinstance(entry, dict) and entry.get("__map__") is True:
            key = f"{{params.get('from')}}->{{params.get('to')}}"
            item = entry["entries"].get(key, False)
        else:
            item = entry
        if isinstance(item, dict) and "__error__" in item:
            resp = {{"id": req_id, "ok": False, "error": item["__error__"]}}
        elif isinstance(item, dict) and "__error_omit__" in item:
            resp = {{"id": req_id, "ok": False}}
        else:
            resp = {{"id": req_id, "ok": True, "result": item}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    else:
        sys.stdout.write(json.dumps({{"id": req_id, "ok": False, "error": f"unknown method: {{method}}"}}) + "\n")
        sys.stdout.flush()
"#
    );
    write_executable(&driver_path, &script);
    driver_path
}

fn minimal_compiled_module(dialect_name: &str) -> CompiledModule {
    let cat = simple_items_catalog();
    let src = "import schema::items;\nquery list_items() { items.map(\\i -> { id: i.id }) }\n";
    let mut module = compile_with_loader(src, &NoopModuleLoader, &cat, &SqliteDialect)
        .unwrap()
        .module;
    module.dialect = dialect_name.to_string();
    module
}

// Parity tests: SubprocessBackend vs in-tree Dialect / Backend implementations

#[test]
fn parity_dialect_metadata_across_all_four_builtins() {
    let dir = TempDir::new("parity_meta");
    let builtins: [&dyn Dialect; 4] = [&SqliteDialect, &PgDialect, &MysqlDialect, &MariadbDialect];
    let all_binops = [
        BinOp::Add,
        BinOp::Sub,
        BinOp::Mul,
        BinOp::Div,
        BinOp::Mod,
        BinOp::Eq,
        BinOp::Ne,
        BinOp::Lt,
        BinOp::Le,
        BinOp::Gt,
        BinOp::Ge,
        BinOp::And,
        BinOp::Or,
        BinOp::In,
        BinOp::Coalesce,
    ];
    let all_unops = [UnOp::Neg, UnOp::Not];

    for expected in builtins {
        let driver = write_fixture_driver(
            dir.path(),
            &format!("drv_{}.py", expected.name()),
            json!({ "info": dialect_info_json(expected) }),
            None,
            None,
        );
        let backend = spawn_backend(expected.name(), &driver).unwrap();
        let actual = backend.dialect();

        assert_eq!(backend.name(), expected.name());
        assert_eq!(actual.name(), expected.name());
        assert_eq!(actual.capabilities(), expected.capabilities());
        assert_eq!(actual.scalar_types(), expected.scalar_types());
        assert_eq!(actual.int_literal_type(), expected.int_literal_type());
        assert_eq!(actual.float_literal_type(), expected.float_literal_type());
        assert_eq!(actual.string_literal_type(), expected.string_literal_type());
        assert_eq!(actual.scalar_fn_names(), expected.scalar_fn_names());
        assert_eq!(actual.scalar_fns(), expected.scalar_fns());
        assert_eq!(actual.scalar_fn_sig("no_such_fn"), None);
        assert_eq!(actual.agg_fn_sig("no_such_agg"), None);
        assert!(!actual.is_scalar("no_such_scalar"));

        for name in expected.scalar_types() {
            let ty = ScalarType::new(name);
            assert!(actual.is_scalar(name), "{}: {name}", expected.name());
            assert_eq!(actual.is_numeric(&ty), expected.is_numeric(&ty));
            assert_eq!(actual.is_orderable(&ty), expected.is_orderable(&ty));
            assert_eq!(actual.is_equatable(&ty), expected.is_equatable(&ty));
            assert_eq!(actual.avg_return_type(&ty), expected.avg_return_type(&ty));
            for op in all_unops {
                assert_eq!(actual.unop_type(op, &ty), expected.unop_type(op, &ty));
            }
            for other in expected.scalar_types() {
                let oty = ScalarType::new(other);
                for op in all_binops {
                    assert_eq!(
                        actual.binop_type(op, &ty, &oty),
                        expected.binop_type(op, &ty, &oty),
                        "{}: {op:?}({name}, {other})",
                        expected.name()
                    );
                }
            }
        }
        for fn_name in expected.scalar_fn_names() {
            assert_eq!(actual.scalar_fn_sig(fn_name), expected.scalar_fn_sig(fn_name));
        }
    }

    // Verify DialectInfo serde defaults and custom agg_fns + avg_return_type fallback.
    let sparse_driver = write_fixture_driver(
        dir.path(),
        "drv_sparse.py",
        json!({
            "info": {
                "protocol_version": BACKEND_PROTOCOL_VERSION,
                "name": "sparse",
                "scalar_types": [
                    {"name": "bool"},
                    {"name": "int", "numeric": true},
                    {"name": "text", "orderable": true, "equatable": true}
                ],
                "agg_fns": [
                    {
                        "name": "median",
                        "sig": {"params": [{"Scalar": "int"}], "ret": {"Scalar": "float64"}}
                    }
                ]
            }
        }),
        None,
        None,
    );
    let sparse = spawn_backend("sparse", &sparse_driver).unwrap();
    let d = sparse.dialect();
    assert_eq!(d.capabilities(), Capabilities::default());
    assert_eq!(d.int_literal_type(), ScalarType::new("int"));
    assert_eq!(d.float_literal_type(), ScalarType::new("float64"));
    assert_eq!(d.string_literal_type(), ScalarType::new("text"));
    assert!(!d.is_numeric(&ScalarType::new("bool")));
    assert!(!d.is_orderable(&ScalarType::new("bool")));
    assert!(!d.is_equatable(&ScalarType::new("bool")));
    assert_eq!(
        d.avg_return_type(&ScalarType::new("int")),
        Some(ScalarType::new("float64"))
    );
    assert_eq!(d.avg_return_type(&ScalarType::new("text")), None);
    let median = d.agg_fn_sig("median").expect("custom agg_fn");
    assert_eq!(median.params, vec![Type::int()]);
    assert_eq!(median.ret, Type::scalar("float64"));
}

#[test]
fn parity_sqlite_can_cast_matrix_and_compile_with_cast() {
    let dir = TempDir::new("parity_cast");
    let driver = write_fixture_driver(
        dir.path(),
        "sqlite_cast.py",
        json!({
            "info": dialect_info_json(&SqliteDialect),
            "can_cast": can_cast_map_json(&SqliteDialect),
        }),
        None,
        None,
    );
    let backend = spawn_backend("sqlite", &driver).unwrap();
    let sub = backend.dialect();

    for a in SqliteDialect.scalar_types() {
        let ta = ScalarType::new(a);
        for b in SqliteDialect.scalar_types() {
            let tb = ScalarType::new(b);
            assert_eq!(sub.can_cast(&ta, &tb), SqliteDialect.can_cast(&ta, &tb));
        }
        assert!(!sub.can_cast(&ta, &ScalarType::new("unknown_t")));
        assert!(!sub.can_cast(&ScalarType::new("unknown_t"), &ta));
    }

    // HostRuntime::eval_cast is not an RPC in BACKEND_PROTOCOL.md (external backends run
    // script-phase evaluation inside run_tests/explain). Verify compilation of cast() matches.
    let ddl = "CREATE TABLE records (id INTEGER PRIMARY KEY, raw TEXT NOT NULL);";
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::records;
query cast_demo(raw: text) {
    let parsed = cast(raw, int);
    records
        .filter(\r -> r.id == parsed)
        .map(\r -> { id_str: cast(r.id, text), n: cast(r.raw, int) })
}
"#;
    let direct = compile_with_loader(src, &NoopModuleLoader, &cat, &SqliteDialect).unwrap();
    let via_sub = compile_with_loader(src, &NoopModuleLoader, &cat, sub).unwrap();
    assert_eq!(direct.interface, via_sub.interface);
    assert_eq!(direct.module, via_sub.module);
    assert_eq!(
        direct.module.content_hash().unwrap(),
        via_sub.module.content_hash().unwrap()
    );
}

#[test]
fn parity_compile_ddl_and_module_hash_across_sqlite_pg_mysql_mariadb() {
    let dir = TempDir::new("parity_ddl");
    let pg_ddl = r#"
CREATE TYPE status_t AS ENUM ('open', 'closed');
CREATE TABLE tickets (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL,
    note TEXT,
    status status_t NOT NULL DEFAULT 'open'
);
"#;
    let mysql_ddl = r#"
CREATE TABLE tickets (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    title VARCHAR(255) NOT NULL,
    note TEXT,
    status ENUM('open', 'closed') NOT NULL DEFAULT 'open'
);
"#;
    let sqlite_ddl = r#"
CREATE TABLE tickets (
    id INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    note TEXT,
    status TEXT NOT NULL DEFAULT 'open',
    label TEXT GENERATED ALWAYS AS (title || ':' || status) STORED
);
"#;
    let src = r#"
import schema::tickets;
query open_tickets() {
    tickets.filter(\t -> t.status == "open").map(\t -> { id: t.id, title: t.title, note: t.note })
}
"#;

    let cases: [(&dyn Dialect, &str); 4] = [
        (&SqliteDialect, sqlite_ddl),
        (&PgDialect, pg_ddl),
        (&MysqlDialect, mysql_ddl),
        (&MariadbDialect, mysql_ddl),
    ];

    for (dialect, ddl) in cases {
        let expected_cat = dialect.load_schema_ddl(ddl).unwrap();
        let log_path = dir.path().join(format!("{}.log", dialect.name()));
        let driver = write_fixture_driver(
            dir.path(),
            &format!("drv_{}.py", dialect.name()),
            json!({
                "info": dialect_info_json(dialect),
                "load_ddl": expected_cat,
            }),
            Some(&log_path),
            None,
        );
        let backend = spawn_backend(dialect.name(), &driver).unwrap();
        let actual_cat = backend.dialect().load_schema_ddl(ddl).unwrap();
        assert_eq!(actual_cat, expected_cat, "catalog mismatch for {}", dialect.name());

        let direct = compile_with_loader(src, &NoopModuleLoader, &expected_cat, dialect).unwrap();
        let via_sub =
            compile_with_loader(src, &NoopModuleLoader, &actual_cat, backend.dialect()).unwrap();
        assert_eq!(direct.interface, via_sub.interface);
        assert_eq!(
            direct.module.content_hash().unwrap(),
            via_sub.module.content_hash().unwrap()
        );
    }

    // Multiple DDL files are concatenated into a single load_ddl RPC call.
    let ddl_a = dir.path().join("01_a.sql");
    let ddl_b = dir.path().join("02_b.sql");
    write_file(&ddl_a, "CREATE TABLE a (id INTEGER PRIMARY KEY);");
    write_file(&ddl_b, "CREATE TABLE b (id INTEGER PRIMARY KEY);");
    let log_path = dir.path().join("multi_ddl.log");
    let driver = write_fixture_driver(
        dir.path(),
        "multi_ddl.py",
        json!({
            "info": dialect_info_json(&SqliteDialect),
            "load_ddl": simple_items_catalog(),
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("sqlite", &driver).unwrap();
    let _ = load_catalog_from_ddl_files(&[ddl_a, ddl_b], backend.dialect()).unwrap();
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let ddl_calls: Vec<&JsonValue> = log.iter().filter(|e| e["method"] == "load_ddl").collect();
    assert_eq!(ddl_calls.len(), 1);
    assert_eq!(
        ddl_calls[0]["params"]["ddl"].as_str().unwrap(),
        "CREATE TABLE a (id INTEGER PRIMARY KEY);\nCREATE TABLE b (id INTEGER PRIMARY KEY);\n"
    );
}

#[test]
fn parity_lower_query_and_lower_mod_including_noop_null() {
    let dir = TempDir::new("parity_lower");
    let ddl = "CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL, active BOOLEAN NOT NULL);";
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::items;

query by_ids(ids: List<int>, active: bool) {
    items.filter(\i -> i.id in ids && i.active == active).map(\i -> { id: i.id, title: i.title })
}

modify add_item(id: int, title: text) {
    items.insert({ id: id, title: title, active: true })
}

type ItemRow = { id: int, title: text, active: bool };

modify maybe_rename(id: int, title: Maybe<text>) {
    var updater: \ItemRow -> ItemRow = \i -> i;
    if let t = title {
        updater = \i -> i { title: t };
    }
    items.filter(\i -> i.id == id).update(updater)
}
"#;
    let compiled = compile_with_loader(src, &NoopModuleLoader, &cat, &SqliteDialect).unwrap();
    let interp = Interpreter::new(&compiled.module, &SqliteRuntime);

    let q_out = interp
        .eval_query_value(
            "by_ids",
            vec![
                Value::List(vec![
                    Value::Scalar(SqliteScalar::Int(1)),
                    Value::Scalar(SqliteScalar::Int(2)),
                ]),
                Value::Scalar(SqliteScalar::Bool(true)),
            ],
        )
        .unwrap();
    let q_shapes: Vec<ParamShape> = q_out.params.iter().map(ParamShape::from_value).collect();
    let expected_q_sql = SqliteDialect
        .lower_to_sql(&q_out.queries[0].graph, &q_shapes)
        .unwrap();

    let ins_out = interp
        .eval_modify(
            "add_item",
            vec![
                Value::Scalar(SqliteScalar::Int(10)),
                Value::Scalar(SqliteScalar::Text("widget".to_string())),
            ],
        )
        .unwrap();
    let ins_shapes: Vec<ParamShape> = ins_out.params.iter().map(ParamShape::from_value).collect();
    let expected_ins_sql = SqliteDialect
        .lower_mod_to_sql(&ins_out.plan, &ins_shapes)
        .unwrap();
    assert!(expected_ins_sql.is_some());

    let noop_out = interp
        .eval_modify(
            "maybe_rename",
            vec![Value::Scalar(SqliteScalar::Int(10)), Value::Unknown],
        )
        .unwrap();
    let noop_shapes: Vec<ParamShape> = noop_out.params.iter().map(ParamShape::from_value).collect();
    assert_eq!(
        SqliteDialect
            .lower_mod_to_sql(&noop_out.plan, &noop_shapes)
            .unwrap(),
        None
    );

    let log_path = dir.path().join("lower.log");
    let driver = write_fixture_driver(
        dir.path(),
        "lower.py",
        json!({
            "info": dialect_info_json(&SqliteDialect),
            "lower_query": expected_q_sql,
            "lower_mod": {
                "__queue__": true,
                "items": [expected_ins_sql, JsonValue::Null],
            }
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("sqlite", &driver).unwrap();
    let sub = backend.dialect();

    let actual_q_sql = sub.lower_to_sql(&q_out.queries[0].graph, &q_shapes).unwrap();
    assert_eq!(actual_q_sql, expected_q_sql);

    let actual_ins_sql = sub.lower_mod_to_sql(&ins_out.plan, &ins_shapes).unwrap();
    assert_eq!(actual_ins_sql, expected_ins_sql);

    let actual_noop_sql = sub.lower_mod_to_sql(&noop_out.plan, &noop_shapes).unwrap();
    assert_eq!(actual_noop_sql, None);
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let q_req = log.iter().find(|e| e["method"] == "lower_query").unwrap();
    assert_eq!(
        q_req["params"]["graph"],
        serde_json::to_value(&q_out.queries[0].graph).unwrap()
    );
    assert_eq!(
        q_req["params"]["param_shapes"],
        serde_json::to_value(&q_shapes).unwrap()
    );
}

#[test]
fn parity_emit_artifacts_postgres_wrappers_unversioned_and_versioned() {
    let dir = TempDir::new("parity_emit");
    let ddl = "CREATE TABLE items (id BIGSERIAL PRIMARY KEY, title TEXT NOT NULL);";
    let src = "import schema::items;\nquery list_items() { items.map(\\i -> { id: i.id }) }\n";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let module = compile_with_loader(src, &NoopModuleLoader, &cat, &PgDialect)
        .unwrap()
        .module;

    let unversioned = rpcql_pg::emit_sql_wrappers("shop", &module).unwrap();
    let versioned = rpcql_pg::emit_sql_wrappers_versioned("shop", &module).unwrap();

    // Direct SubprocessBackend::emit_artifacts parity.
    let log_path = dir.path().join("emit.log");
    let driver = write_fixture_driver(
        dir.path(),
        "pg_emit.py",
        json!({
            "info": dialect_info_json(&PgDialect),
            "load_ddl": cat,
            "emit_artifacts": {
                "__queue__": true,
                "items": [
                    [{"filename": "shop.sql", "content": unversioned}],
                    [{"filename": "shop.sql", "content": versioned}],
                ]
            }
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("postgres", &driver).unwrap();
    let a1 = backend
        .emit_artifacts("shop", &module, &json!({"versioned": false}))
        .unwrap();
    let a2 = backend
        .emit_artifacts("shop", &module, &json!({"versioned": true}))
        .unwrap();
    assert_eq!(
        a1,
        vec![EmittedArtifact {
            filename: "shop.sql".to_string(),
            content: unversioned.clone(),
        }]
    );
    assert_eq!(
        a2,
        vec![EmittedArtifact {
            filename: "shop.sql".to_string(),
            content: versioned.clone(),
        }]
    );
    drop(backend);

    // End-to-end rpcqlc compile --dialect postgres --backend ... --pg-sql-out [--pg-versioned].
    let ddl_path = dir.path().join("schema.sql");
    let src_path = dir.path().join("queries.rpcql");
    let direct_sql = dir.path().join("direct_ver.sql");
    let sub_sql = dir.path().join("sub_ver.sql");
    let iface_out = dir.path().join("iface.json");
    write_file(&ddl_path, ddl);
    write_file(&src_path, src);

    let ok_direct = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--interface-out",
            iface_out.to_str().unwrap(),
            "--pg-sql-out",
            direct_sql.to_str().unwrap(),
            "--module-name",
            "shop",
            "--pg-versioned",
        ])
        .output()
        .unwrap();
    assert!(ok_direct.status.success(), "{}", String::from_utf8_lossy(&ok_direct.stderr));

    let cli_log = dir.path().join("cli_emit.log");
    let cli_driver = write_fixture_driver(
        dir.path(),
        "pg_cli_emit.py",
        json!({
            "info": dialect_info_json(&PgDialect),
            "load_ddl": cat,
            "emit_artifacts": [
                {"filename": "shop.sql", "content": versioned},
                {"filename": "extra_ignored.sql", "content": "-- ignored second artifact"},
            ],
        }),
        Some(&cli_log),
        None,
    );
    let ok_sub = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--backend",
            cli_driver.to_str().unwrap(),
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--interface-out",
            iface_out.to_str().unwrap(),
            "--pg-sql-out",
            sub_sql.to_str().unwrap(),
            "--module-name",
            "shop",
            "--pg-versioned",
        ])
        .output()
        .unwrap();
    assert!(ok_sub.status.success(), "{}", String::from_utf8_lossy(&ok_sub.stderr));
    assert_eq!(
        fs::read_to_string(&sub_sql).unwrap(),
        fs::read_to_string(&direct_sql).unwrap()
    );
    let cli_entries = read_jsonl_log(&cli_log);
    let emit_req = cli_entries.iter().find(|e| e["method"] == "emit_artifacts").unwrap();
    assert_eq!(emit_req["params"]["module_name"], "shop");
    assert_eq!(emit_req["params"]["options"]["versioned"], true);

    // Empty artifacts list fails rpcqlc compile cleanly.
    let empty_driver = write_fixture_driver(
        dir.path(),
        "pg_empty_emit.py",
        json!({
            "info": dialect_info_json(&PgDialect),
            "load_ddl": cat,
            "emit_artifacts": [],
        }),
        None,
        None,
    );
    let empty_out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--backend",
            empty_driver.to_str().unwrap(),
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--interface-out",
            iface_out.to_str().unwrap(),
            "--pg-sql-out",
            sub_sql.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!empty_out.status.success());
    assert!(
        String::from_utf8_lossy(&empty_out.stderr).contains("emitted no SQL wrapper artifact"),
        "{}",
        String::from_utf8_lossy(&empty_out.stderr)
    );
}

#[test]
fn parity_run_tests_and_explain_roundtrip_over_subprocess() {
    let dir = TempDir::new("parity_test_explain");
    let ddl = "CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL);";
    let src = r#"
import schema::items;
query count_items() { items.map(\i -> { id: i.id }) }
suite s {
    test t_ok() {
        assert_eq(count_items(), []);
    }
    test t_fail() {
        assert_eq(count_items(), [{ id: 99 }]);
    }
}
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let plan = compile_for_tests(src, Vec::new(), &MemoryModuleLoader::new(), &cat, &SqliteDialect)
        .unwrap();
    let expected_summary = rpcql_sqlite::run_test_plan(&plan, ddl, None).unwrap();
    assert_eq!(expected_summary.passed, 1);
    assert_eq!(expected_summary.failed, 1);

    let log_path = dir.path().join("te.log");
    let driver = write_fixture_driver(
        dir.path(),
        "te.py",
        json!({
            "info": dialect_info_json(&SqliteDialect),
            "run_tests": expected_summary,
            "explain": {"output": "-- custom explain\nSELECT 1;\n"},
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("sqlite", &driver).unwrap();
    let actual_summary = backend
        .run_tests(&plan, ddl, Some("sqlite://:memory:"), Some("t_"))
        .unwrap();
    assert_eq!(actual_summary, expected_summary);

    let args_val = json!({"x": 42});
    let explained = backend
        .explain(ExplainRequest {
            module: &plan.module,
            entry: "count_items",
            args: &args_val,
            sql_only: true,
            db_url: Some("sqlite://:memory:"),
            ddl_sql: Some(ddl),
        })
        .unwrap();
    assert_eq!(explained, "-- custom explain\nSELECT 1;\n");
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let rt = log.iter().find(|e| e["method"] == "run_tests").unwrap();
    assert_eq!(rt["params"]["ddl_sql"], ddl);
    assert_eq!(rt["params"]["db_url"], "sqlite://:memory:");
    assert_eq!(rt["params"]["filter"], "t_");
    assert_eq!(rt["params"]["plan"], serde_json::to_value(&plan).unwrap());

    let ex = log.iter().find(|e| e["method"] == "explain").unwrap();
    assert_eq!(ex["params"]["entry"], "count_items");
    assert_eq!(ex["params"]["args"], args_val);
    assert_eq!(ex["params"]["sql_only"], true);
    assert_eq!(ex["params"]["db_url"], "sqlite://:memory:");
    assert_eq!(ex["params"]["ddl_sql"], ddl);
}

#[test]
fn compile_enforces_remaining_capability_flags_from_subprocess_info() {
    let dir = TempDir::new("caps");
    let mut info = minimal_info_json("capdb");
    info["capabilities"] = json!(Capabilities {
        returning: true,
        full_outer_join: false,
        targeted_on_conflict: false,
        framed_ranking_windows: true,
        row_locking: false,
        row_lock_share_modifiers: false,
        row_lock_outer_join: false,
    });
    let driver = write_fixture_driver(dir.path(), "capdb.py", json!({ "info": info }), None, None);
    let backend = spawn_backend("capdb", &driver).unwrap();
    let mut cat = simple_items_catalog();
    let mut other_cols = BTreeMap::new();
    other_cols.insert("id".to_string(), Type::int());
    cat.add_table(TableSchema::new("other", other_cols));

    let rejected = [
        (
            "outer_join",
            "import schema::items; import schema::other; query q() { items.outer_join(other, \\(i, o) -> i.id == o.id).map(\\r -> { id: r.id }) }",
        ),
        (
            "targeted_on_conflict",
            "import schema::items; modify m(id: int, t: text) { items.insert({ id: id, title: t }).on_conflict(:id) }",
        ),
        (
            "lock_for_update",
            "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_update() }",
        ),
        (
            "lock_for_share",
            "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_share() }",
        ),
    ];
    // Confirm the same snippets compile cleanly when all capabilities are enabled.
    let full_drv = write_fixture_driver(
        dir.path(),
        "fullcap.py",
        json!({ "info": minimal_info_json("fullcap") }),
        None,
        None,
    );
    let full_backend = spawn_backend("fullcap", &full_drv).unwrap();
    for (label, src) in rejected {
        assert!(
            compile_with_loader(src, &NoopModuleLoader, &cat, full_backend.dialect()).is_ok(),
            "expected {label} to compile with default capabilities: {:?}",
            compile_with_loader(src, &NoopModuleLoader, &cat, full_backend.dialect()).err()
        );
        assert!(
            compile_with_loader(src, &NoopModuleLoader, &cat, backend.dialect()).is_err(),
            "expected capability rejection for {label}"
        );
    }

    // row_locking = true with row_lock_share_modifiers = false accepts bare lock_for_share()
    // and lock_for_update(nowait), while rejecting lock_for_share(nowait) / skip_locked.
    let mut maria_info = minimal_info_json("mariacap");
    maria_info["capabilities"] = json!(Capabilities {
        row_locking: true,
        row_lock_share_modifiers: false,
        ..Capabilities::default()
    });
    let maria_drv = write_fixture_driver(
        dir.path(),
        "mariacap.py",
        json!({ "info": maria_info }),
        None,
        None,
    );
    let maria = spawn_backend("mariacap", &maria_drv).unwrap();
    assert!(
        compile_with_loader(
            "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_share() }",
            &NoopModuleLoader,
            &cat,
            maria.dialect()
        )
        .is_ok()
    );
    assert!(
        compile_with_loader(
            "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_update(nowait) }",
            &NoopModuleLoader,
            &cat,
            maria.dialect()
        )
        .is_ok()
    );
    for bad in [
        "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_share(nowait) }",
        "import schema::items; query q() { items.map(\\i -> { id: i.id }).lock_for_share(skip_locked) }",
    ] {
        assert!(
            compile_with_loader(bad, &NoopModuleLoader, &cat, maria.dialect()).is_err(),
            "expected rejection for: {bad}"
        );
    }
}

// Wire-level edge cases & protocol framing

#[test]
fn wire_missing_non_executable_and_directory_backend_binaries() {
    let dir = TempDir::new("spawn_err");
    let missing = dir.path().join("does_not_exist");
    let err = spawn_backend("x", &missing).err().unwrap();
    assert!(err.contains("failed to spawn backend executable"), "{err}");

    let non_exec = dir.path().join("not_exec.sh");
    write_file(&non_exec, "#!/bin/sh\necho hi\n");
    fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
    let err = spawn_backend("x", &non_exec).err().unwrap();
    assert!(err.contains("failed to spawn backend executable"), "{err}");

    let err = spawn_backend("x", dir.path()).err().unwrap();
    assert!(err.contains("failed to spawn backend executable"), "{err}");

    // Passing --backend with a built-in dialect does not fall back to the built-in.
    let src = dir.path().join("q.rpcql");
    let ddl = dir.path().join("s.sql");
    write_file(&src, "");
    write_file(&ddl, "");
    let out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            "sqlite",
            "--backend",
            missing.to_str().unwrap(),
            "--ddl",
            ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("failed to spawn backend executable"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn wire_spawn_validation_protocol_version_name_and_reaping() {
    let dir = TempDir::new("spawn_val");

    let cases = [
        (
            "ver0",
            json!({"protocol_version": 0, "name": "x"}),
            "protocol_version 0 (expected 1)",
        ),
        (
            "ver2",
            json!({"protocol_version": 2, "name": "x"}),
            "protocol_version 2 (expected 1)",
        ),
        (
            "wrong_name",
            json!({"protocol_version": 1, "name": "other"}),
            "reported dialect `other` (expected `x`)",
        ),
        ("malformed", json!({}), "returned malformed result for `info`"),
    ];

    for (label, info, needle) in cases {
        let pid_path = dir.path().join(format!("{label}.pid"));
        let drv = write_fixture_driver(
            dir.path(),
            &format!("{label}.py"),
            json!({ "info": info }),
            None,
            Some(&pid_path),
        );
        let err = spawn_backend("x", &drv).err().unwrap();
        assert!(err.contains(needle), "{label}: got `{err}`, expected `{needle}`");
        let pid: u32 = fs::read_to_string(&pid_path).unwrap().trim().parse().unwrap();
        assert_pid_reaped(pid);
    }
}

#[test]
fn wire_malformed_jsonl_truncated_and_invalid_utf8() {
    let dir = TempDir::new("wire_bad");

    let bad_info = dir.path().join("bad_info.py");
    write_executable(
        &bad_info,
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.write('{not json}\\n')\nsys.stdout.flush()\n",
    );
    let err = spawn_backend("x", &bad_info).err().unwrap();
    assert!(err.contains("returned invalid JSON for `info`"), "{err}");

    let trunc = dir.path().join("trunc.py");
    write_executable(
        &trunc,
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.write('{\"id\":1,\"ok\":')\nsys.stdout.flush()\n",
    );
    let err = spawn_backend("x", &trunc).err().unwrap();
    assert!(err.contains("returned invalid JSON for `info`"), "{err}");

    let bad_utf8 = dir.path().join("bad_utf8.py");
    write_executable(
        &bad_utf8,
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.buffer.write(b'{\"id\":1,\"ok\":true,\"result\":\"\\xff\"}\\n')\nsys.stdout.buffer.flush()\n",
    );
    let err = spawn_backend("x", &bad_utf8).err().unwrap();
    assert!(err.contains("failed reading `info` response"), "{err}");

    // Truncated JSON mid-stream on the second RPC (load_ddl).
    let info_line = serde_json::to_string(&json!({
        "id": 1,
        "ok": true,
        "result": minimal_info_json("x"),
    }))
    .unwrap();
    let mid_trunc = dir.path().join("mid_trunc.py");
    write_executable(
        &mid_trunc,
        &format!(
            "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.write({:?} + '\\n')\nsys.stdout.flush()\nsys.stdin.readline()\nsys.stdout.write('{{\"id\":2,\"ok\":true,\"res')\nsys.stdout.flush()\n",
            info_line
        ),
    );
    let backend = spawn_backend("x", &mid_trunc).unwrap();
    let err = backend.dialect().load_schema_ddl("").unwrap_err().0;
    assert!(err.contains("returned invalid JSON for `load_ddl`"), "{err}");
}

#[test]
fn wire_whitespace_crlf_blank_line_no_trailing_newline_and_envelope_fields() {
    let dir = TempDir::new("wire_ws");
    let info_json = serde_json::to_string(&minimal_info_json("x")).unwrap();
    let cat_json = serde_json::to_string(&simple_items_catalog()).unwrap();

    // Leading/trailing spaces/tabs, CRLF, extra envelope field, ok:true + unused error,
    // ok:false + unused result, and valid JSON without trailing newline at EOF.
    let ws_drv = dir.path().join("ws.py");
    write_executable(
        &ws_drv,
        &format!(
            r#"#!/usr/bin/env python3
import sys
resps = [
    b'   \t {{"id":1,"ok":true,"result":{info},"extra":123,"error":"ignored"}} \t \r\n',
    b'  {{"id":2,"ok":true,"result":{cat}}}  \r\n',
    b'{{"id":3,"ok":false,"error":"explicit err","result":{cat}}}\n',
    b'{{"id":4,"ok":true,"result":{cat}}}',
]
for r in resps:
    if not sys.stdin.readline():
        break
    sys.stdout.buffer.write(r)
    sys.stdout.buffer.flush()
"#,
            info = info_json,
            cat = cat_json,
        ),
    );
    let backend = spawn_backend("x", &ws_drv).unwrap();
    assert_eq!(backend.dialect().load_schema_ddl("").unwrap(), simple_items_catalog());
    assert_eq!(
        backend.dialect().load_schema_ddl("").unwrap_err().0,
        "explicit err"
    );
    assert_eq!(backend.dialect().load_schema_ddl("").unwrap(), simple_items_catalog());

    // Blank line before response fails strict single-line JSONL parsing.
    let blank_drv = dir.path().join("blank.py");
    write_executable(
        &blank_drv,
        &format!(
            "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.write('\\n{{\"id\":1,\"ok\":true,\"result\":{info}}}\\n')\nsys.stdout.flush()\n",
            info = info_json,
        ),
    );
    let err = spawn_backend("x", &blank_drv).err().unwrap();
    assert!(err.contains("returned invalid JSON for `info`"), "{err}");
}

#[test]
fn wire_eof_mid_stream_and_nonzero_exit_code() {
    let dir = TempDir::new("wire_eof");

    // Exit non-zero immediately with no output.
    let exit_info = dir.path().join("exit_info.py");
    write_executable(
        &exit_info,
        "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.exit(42)\n",
    );
    let err = spawn_backend("x", &exit_info).err().unwrap();
    assert!(err.contains("closed stdout unexpectedly while handling `info`"), "{err}");

    // Succeed on info, then exit non-zero on load_ddl.
    let info_line = serde_json::to_string(&json!({
        "id": 1,
        "ok": true,
        "result": minimal_info_json("x"),
    }))
    .unwrap();
    let exit_mid = dir.path().join("exit_mid.py");
    write_executable(
        &exit_mid,
        &format!(
            "#!/usr/bin/env python3\nimport sys\nsys.stdin.readline()\nsys.stdout.write({:?} + '\\n')\nsys.stdout.flush()\nsys.stdin.readline()\nsys.exit(17)\n",
            info_line
        ),
    );
    let backend = spawn_backend("x", &exit_mid).unwrap();
    let err = backend.dialect().load_schema_ddl("").unwrap_err().0;
    assert!(
        err.contains("closed stdout unexpectedly while handling `load_ddl`"),
        "{err}"
    );
    drop(backend);

    // Close stdout without exiting immediately; verify EOF error and that Drop kills/reaps it.
    let pid_path = dir.path().join("close_stdout.pid");
    let close_stdout = dir.path().join("close_stdout.py");
    write_executable(
        &close_stdout,
        &format!(
            "#!/usr/bin/env python3\nimport os, sys, time\nopen({pid:?}, 'w').write(str(os.getpid()))\nsys.stdin.readline()\nsys.stdout.write({info:?} + '\\n')\nsys.stdout.flush()\nsys.stdin.readline()\nos.close(1)\ntime.sleep(30)\n",
            pid = pid_path.to_string_lossy(),
            info = info_line,
        ),
    );
    let backend = spawn_backend("x", &close_stdout).unwrap();
    let err = backend.dialect().load_schema_ddl("").unwrap_err().0;
    assert!(err.contains("closed stdout unexpectedly"), "{err}");
    drop(backend);
    let pid: u32 = fs::read_to_string(&pid_path).unwrap().trim().parse().unwrap();
    assert_pid_reaped(pid);
}

#[test]
fn wire_noisy_stderr_does_not_corrupt_stdout_jsonl() {
    let dir = TempDir::new("wire_stderr");
    let info_json = serde_json::to_string(&minimal_info_json("noisy")).unwrap();
    let cat_json = serde_json::to_string(&simple_items_catalog()).unwrap();
    let drv = dir.path().join("noisy.py");
    write_executable(
        &drv,
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
INFO = json.loads({info:?})
CAT = json.loads({cat:?})
for i in range(50):
    sys.stderr.write(json.dumps({{"id": 999, "ok": False, "error": f"fake stderr noise {{i}}"}}) + "\n")
sys.stderr.flush()
for raw in sys.stdin:
    req = json.loads(raw)
    sys.stderr.write("not json stderr line\n")
    sys.stderr.flush()
    if req["method"] == "info":
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True, "result": INFO}}) + "\n")
    elif req["method"] == "load_ddl":
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True, "result": CAT}}) + "\n")
    elif req["method"] == "shutdown":
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True, "result": {{}}}}) + "\n")
        sys.stdout.flush()
        break
    sys.stdout.flush()
"#,
            info = info_json,
            cat = cat_json,
        ),
    );

    // Run via rpcqlc compile so inherited stderr is captured and does not pollute stdout interface.json.
    let src = dir.path().join("q.rpcql");
    let ddl = dir.path().join("s.sql");
    write_file(
        &src,
        "import schema::items;\nquery get_all() { items.map(\\i -> { id: i.id }) }\n",
    );
    write_file(&ddl, "-- noisy\n");

    let out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            "noisy",
            "--backend",
            drv.to_str().unwrap(),
            "--ddl",
            ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let iface: InterfaceSchema = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(iface.dialect, "noisy");
    assert_eq!(iface.queries.len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("fake stderr noise"),
        "expected inherited stderr to contain driver logs"
    );
}

#[test]
fn wire_mismatched_response_id_and_spurious_extra_line() {
    let dir = TempDir::new("wire_id");
    let info_json = serde_json::to_string(&minimal_info_json("x")).unwrap();
    let cat_json = serde_json::to_string(&simple_items_catalog()).unwrap();

    let mismatch_drv = dir.path().join("mismatch.py");
    write_executable(
        &mismatch_drv,
        &format!(
            r#"#!/usr/bin/env python3
import sys
sys.stdin.readline()
sys.stdout.write('{{"id":1,"ok":true,"result":{info}}}\n')
sys.stdout.flush()
sys.stdin.readline()
sys.stdout.write('{{"id":999,"ok":true,"result":{cat}}}\n')
sys.stdout.flush()
"#,
            info = info_json,
            cat = cat_json,
        ),
    );
    let backend = spawn_backend("x", &mismatch_drv).unwrap();
    let err = backend.dialect().load_schema_ddl("").unwrap_err().0;
    assert!(err.contains("mismatched response id 999 (expected 2)"), "{err}");

    // Spurious extra line on request 2 causes request 3 to see stale id 2.
    let extra_drv = dir.path().join("extra.py");
    write_executable(
        &extra_drv,
        &format!(
            r#"#!/usr/bin/env python3
import sys
sys.stdin.readline()
sys.stdout.write('{{"id":1,"ok":true,"result":{info}}}\n')
sys.stdout.flush()
sys.stdin.readline()
sys.stdout.write('{{"id":2,"ok":true,"result":{cat}}}\n{{"id":2,"ok":true,"result":{cat}}}\n')
sys.stdout.flush()
sys.stdin.readline()
sys.stdout.write('{{"id":3,"ok":true,"result":{cat}}}\n')
sys.stdout.flush()
"#,
            info = info_json,
            cat = cat_json,
        ),
    );
    let backend = spawn_backend("x", &extra_drv).unwrap();
    assert!(backend.dialect().load_schema_ddl("").is_ok());
    let err = backend.dialect().load_schema_ddl("").unwrap_err().0;
    assert!(err.contains("mismatched response id 2 (expected 3)"), "{err}");
}

#[test]
fn wire_error_propagation_unknown_method_and_session_recovery() {
    let dir = TempDir::new("wire_err");

    // info returning ok:false fails spawn.
    let info_err = write_fixture_driver(
        dir.path(),
        "info_err.py",
        json!({ "info": {"__error__": "init exploded"} }),
        None,
        None,
    );
    assert_eq!(spawn_backend("x", &info_err).err().unwrap(), "init exploded");

    // info returning ok:false with omitted error produces fallback message.
    let info_omit = write_fixture_driver(
        dir.path(),
        "info_omit.py",
        json!({ "info": {"__error_omit__": true} }),
        None,
        None,
    );
    assert!(
        spawn_backend("x", &info_omit)
            .err()
            .unwrap()
            .contains("failed `info`")
    );

    // Subsequent errors (explicit, omitted, null, malformed result, unknown method) do not poison the pipe.
    let log_path = dir.path().join("recover.log");
    let drv = write_fixture_driver(
        dir.path(),
        "recover.py",
        json!({
            "info": minimal_info_json("x"),
            "load_ddl": {
                "__queue__": true,
                "items": [
                    {"__error__": "unknown method: load_ddl"},
                    {"__error_omit__": true},
                    {"__error__": JsonValue::Null},
                    "not-a-catalog",
                    simple_items_catalog(),
                ]
            },
            "emit_artifacts": {"__error__": "emit boom"},
            "explain": {"__error__": "explain boom"},
            "run_tests": {"__error__": "test boom"},
            // lower_query and lower_mod intentionally omitted -> driver returns unknown method error.
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("x", &drv).unwrap();
    let d = backend.dialect();

    assert_eq!(d.load_schema_ddl("").unwrap_err().0, "unknown method: load_ddl");
    assert!(d.load_schema_ddl("").unwrap_err().0.contains("failed `load_ddl`"));
    assert!(d.load_schema_ddl("").unwrap_err().0.contains("failed `load_ddl`"));
    assert!(
        d.load_schema_ddl("")
            .unwrap_err()
            .0
            .contains("returned malformed result for `load_ddl`")
    );
    assert_eq!(d.load_schema_ddl("").unwrap(), simple_items_catalog());

    let module = minimal_compiled_module("x");
    let plan = compile_for_tests(
        "import schema::items;\nquery q() { items.map(\\i -> { id: i.id }) }\n",
        Vec::new(),
        &NoopModuleLoader,
        &simple_items_catalog(),
        &SqliteDialect,
    )
    .unwrap();
    assert_eq!(
        backend.emit_artifacts("m", &module, &json!({})).unwrap_err(),
        "emit boom"
    );
    assert_eq!(
        backend
            .explain(ExplainRequest {
                module: &module,
                entry: "list_items",
                args: &json!([]),
                sql_only: true,
                db_url: None,
                ddl_sql: None,
            })
            .unwrap_err(),
        "explain boom"
    );
    assert_eq!(
        backend.run_tests(&plan, "", None, None).unwrap_err(),
        "test boom"
    );

    let interp = Interpreter::new(&plan.module, &SqliteRuntime);
    let q_out = interp.eval_query_value("q", vec![]).unwrap();
    assert_eq!(
        d.lower_to_sql(&q_out.queries[0].graph, &[]).unwrap_err().0,
        "unknown method: lower_query"
    );

    let mod_compiled = compile_with_loader(
        "import schema::items;\nmodify m() { items.filter(\\_ -> true).delete() }\n",
        &NoopModuleLoader,
        &simple_items_catalog(),
        &SqliteDialect,
    )
    .unwrap();
    let m_out = Interpreter::new(&mod_compiled.module, &SqliteRuntime)
        .eval_modify("m", vec![])
        .unwrap();
    assert_eq!(
        d.lower_mod_to_sql(&m_out.plan, &[]).unwrap_err().0,
        "unknown method: lower_mod"
    );
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let pids: Vec<i64> = log.iter().map(|e| e["pid"].as_i64().unwrap()).collect();
    assert!(pids.iter().all(|&p| p == pids[0]), "expected single PID across recovery");
}

#[test]
fn wire_large_payload_exceeding_pipe_buffer() {
    let dir = TempDir::new("wire_large");
    let big_ddl = format!("-- {}\n", "A".repeat(300_000));
    let big_artifact = "X".repeat(300_000);
    let log_path = dir.path().join("large.log");
    let drv = write_fixture_driver(
        dir.path(),
        "large.py",
        json!({
            "info": minimal_info_json("big"),
            "load_ddl": simple_items_catalog(),
            "emit_artifacts": [{"filename": "big.sql", "content": big_artifact}],
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("big", &drv).unwrap();
    assert_eq!(backend.dialect().load_schema_ddl(&big_ddl).unwrap(), simple_items_catalog());
    let arts = backend
        .emit_artifacts("m", &minimal_compiled_module("big"), &json!({}))
        .unwrap();
    assert_eq!(arts[0].content.len(), 300_000);
    assert_eq!(arts[0].content, big_artifact);
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let ddl_req = log.iter().find(|e| e["method"] == "load_ddl").unwrap();
    assert_eq!(ddl_req["params"]["ddl"].as_str().unwrap(), big_ddl);
}

#[test]
fn wire_unicode_and_special_chars_roundtrip() {
    let dir = TempDir::new("wire_unicode");
    let tricky = "café 日本語 🦀 \"quoted\" \\backslash\\ \ttab\nnewline\rcr";
    let log_path = dir.path().join("uni.log");
    let drv = write_fixture_driver(
        dir.path(),
        "uni.py",
        json!({
            "info": minimal_info_json("uni"),
            "load_ddl": simple_items_catalog(),
            "emit_artifacts": [{"filename": "uni.sql", "content": tricky}],
            "explain": {"__error__": tricky},
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("uni", &drv).unwrap();
    assert!(backend.dialect().load_schema_ddl(tricky).is_ok());
    let arts = backend
        .emit_artifacts("m", &minimal_compiled_module("uni"), &json!({}))
        .unwrap();
    assert_eq!(arts[0].content, tricky);
    let err = backend
        .explain(ExplainRequest {
            module: &minimal_compiled_module("uni"),
            entry: "list_items",
            args: &json!([tricky]),
            sql_only: true,
            db_url: None,
            ddl_sql: Some(tricky),
        })
        .unwrap_err();
    assert_eq!(err, tricky);
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let ddl_req = log.iter().find(|e| e["method"] == "load_ddl").unwrap();
    assert_eq!(ddl_req["params"]["ddl"].as_str().unwrap(), tricky);
    let ex_req = log.iter().find(|e| e["method"] == "explain").unwrap();
    assert_eq!(ex_req["params"]["args"][0].as_str().unwrap(), tricky);
    assert_eq!(ex_req["params"]["ddl_sql"].as_str().unwrap(), tricky);
}

#[test]
fn wire_sequential_and_concurrent_calls_single_process_and_drop_reaps() {
    let dir = TempDir::new("wire_seq");
    let log_path = dir.path().join("seq.log");
    let pid_path = dir.path().join("seq.pid");
    let drv = write_fixture_driver(
        dir.path(),
        "seq.py",
        json!({
            "info": minimal_info_json("seq"),
            "load_ddl": simple_items_catalog(),
            "lower_query": SqlQuery { sql: "SELECT 1".to_string(), param_bindings: vec![] },
            "lower_mod": JsonValue::Null,
            "emit_artifacts": [],
            "run_tests": TestSummary::default(),
            "explain": {"output": "ok\n"},
        }),
        Some(&log_path),
        Some(&pid_path),
    );
    let backend = Arc::new(spawn_backend("seq", &drv).unwrap());

    for i in 0..8 {
        let cat = backend
            .dialect()
            .load_schema_ddl(&format!("-- seq {i}"))
            .unwrap();
        assert_eq!(cat, simple_items_catalog());
    }

    // Two threads sharing Arc<SubprocessBackend> serialize cleanly via Mutex.
    let b1 = Arc::clone(&backend);
    let b2 = Arc::clone(&backend);
    let t1 = std::thread::spawn(move || {
        for i in 0..5 {
            assert!(b1.dialect().load_schema_ddl(&format!("t1-{i}")).is_ok());
        }
    });
    let t2 = std::thread::spawn(move || {
        for i in 0..5 {
            assert!(b2.dialect().load_schema_ddl(&format!("t2-{i}")).is_ok());
        }
    });
    t1.join().unwrap();
    t2.join().unwrap();

    drop(backend);
    let pid: u32 = fs::read_to_string(&pid_path).unwrap().trim().parse().unwrap();
    assert_pid_reaped(pid);

    let log = read_jsonl_log(&log_path);
    let non_shutdown: Vec<&JsonValue> = log.iter().filter(|e| e["method"] != "shutdown").collect();
    assert_eq!(non_shutdown.len(), 1 + 8 + 10);
    for (idx, entry) in non_shutdown.iter().enumerate() {
        assert_eq!(entry["id"].as_u64().unwrap(), (idx + 1) as u64);
        assert_eq!(entry["pid"].as_u64().unwrap(), pid as u64);
    }
}

#[test]
fn rpcqlc_cli_subprocess_compile_test_explain_wiring() {
    let dir = TempDir::new("cli_wire");
    let src = dir.path().join("q.rpcql");
    let ddl1 = dir.path().join("1.sql");
    let ddl2 = dir.path().join("2.sql");
    let schema_json = dir.path().join("schema.json");
    let args_file = dir.path().join("args.json");
    write_file(
        &src,
        "import schema::items;\nquery get_item(id: int) { items.filter(\\i -> i.id == id).map(\\i -> { id: i.id }) }\n",
    );
    write_file(&ddl1, "-- part 1");
    write_file(&ddl2, "-- part 2");
    write_file(
        &schema_json,
        &serde_json::to_string(&simple_items_catalog()).unwrap(),
    );
    write_file(&args_file, r#"{"id": 7}"#);

    // compile --schema-json skips load_ddl RPC entirely.
    let log_sj = dir.path().join("sj.log");
    let drv_sj = write_fixture_driver(
        dir.path(),
        "sj.py",
        json!({
            "info": minimal_info_json("cust"),
            "load_ddl": {"__error__": "should not be called"},
            "explain": {"output": "no trailing newline"},
        }),
        Some(&log_sj),
        None,
    );
    let out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            "cust",
            "--backend",
            drv_sj.to_str().unwrap(),
            "--schema-json",
            schema_json.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let sj_log = read_jsonl_log(&log_sj);
    assert!(sj_log.iter().all(|e| e["method"] != "load_ddl"));

    // compile --pg-sql-out with custom dialect is rejected.
    let pg_out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            src.to_str().unwrap(),
            "--dialect",
            "cust",
            "--backend",
            drv_sj.to_str().unwrap(),
            "--schema-json",
            schema_json.to_str().unwrap(),
            "--pg-sql-out",
            dir.path().join("w.sql").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!pg_out.status.success());
    assert!(
        String::from_utf8_lossy(&pg_out.stderr).contains("only be used with `--dialect postgres`")
    );

    // explain --schema-json sends ddl_sql: null, raw object args from --args-file, and appends newline.
    let _ = fs::remove_file(&log_sj);
    let ex_out = Command::new(rpcqlc_bin())
        .args([
            "explain",
            src.to_str().unwrap(),
            "get_item",
            "--dialect",
            "cust",
            "--backend",
            drv_sj.to_str().unwrap(),
            "--schema-json",
            schema_json.to_str().unwrap(),
            "--args-file",
            args_file.to_str().unwrap(),
            "--sql-only",
        ])
        .env("DATABASE_URL", "cust://fallback")
        .env("RPCQL_DB_URL", "cust://preferred")
        .output()
        .unwrap();
    assert!(ex_out.status.success(), "{}", String::from_utf8_lossy(&ex_out.stderr));
    assert_eq!(String::from_utf8_lossy(&ex_out.stdout), "no trailing newline\n");
    let ex_log = read_jsonl_log(&log_sj);
    let ex_req = ex_log.iter().find(|e| e["method"] == "explain").unwrap();
    assert_eq!(ex_req["params"]["ddl_sql"], JsonValue::Null);
    assert_eq!(ex_req["params"]["args"], json!({"id": 7}));
    assert_eq!(ex_req["params"]["db_url"], "cust://preferred");
    assert_eq!(ex_req["params"]["sql_only"], true);

    // test forwards --filter, --db-url overriding RPCQL_TEST_DB_URL, and returns exit 1 on failure.
    let log_t = dir.path().join("t.log");
    let drv_t = write_fixture_driver(
        dir.path(),
        "t.py",
        json!({
            "info": minimal_info_json("cust"),
            "load_ddl": simple_items_catalog(),
            "run_tests": TestSummary {
                passed: 1,
                failed: 1,
                outcomes: vec![
                    TestCaseOutcome { full_name: "s::ok".to_string(), error: None },
                    TestCaseOutcome { full_name: "s::bad".to_string(), error: Some("line1\nline2".to_string()) },
                ],
            },
        }),
        Some(&log_t),
        None,
    );
    let t_out = Command::new(rpcqlc_bin())
        .args([
            "test",
            src.to_str().unwrap(),
            "--dialect",
            "cust",
            "--backend",
            drv_t.to_str().unwrap(),
            "--ddl",
            ddl1.to_str().unwrap(),
            "--ddl",
            ddl2.to_str().unwrap(),
            "--filter",
            "s::",
            "--db-url",
            "cust://flag",
        ])
        .env("RPCQL_TEST_DB_URL", "cust://env")
        .output()
        .unwrap();
    assert!(!t_out.status.success());
    let t_stdout = String::from_utf8_lossy(&t_out.stdout);
    assert!(t_stdout.contains("test s::ok ... ok"), "{t_stdout}");
    assert!(t_stdout.contains("test s::bad ... FAILED"), "{t_stdout}");
    assert!(t_stdout.contains("    line1\n    line2"), "{t_stdout}");
    assert!(t_stdout.contains("1 passed; 1 failed"), "{t_stdout}");
    let t_log = read_jsonl_log(&log_t);
    let rt = t_log.iter().find(|e| e["method"] == "run_tests").unwrap();
    assert_eq!(rt["params"]["filter"], "s::");
    assert_eq!(rt["params"]["db_url"], "cust://flag");
    assert_eq!(rt["params"]["ddl_sql"], "-- part 1\n-- part 2\n");
}

// String dialect registry & rpcql.toml custom dialect lookup

#[test]
fn registry_rpcqlc_unknown_empty_whitespace_mock_and_case_sensitivity() {
    let dir = TempDir::new("reg_unknown");
    let src = dir.path().join("q.rpcql");
    let ddl = dir.path().join("s.sql");
    write_file(&src, "");
    write_file(&ddl, "");

    let invalid = [
        "duckdb",
        "",
        " sqlite ",
        "mock",
        "SQLite",
        "SQLITE",
        "Postgres",
        "POSTGRES",
        "MySQL",
        "MariaDB",
    ];
    for name in invalid {
        let out = Command::new(rpcqlc_bin())
            .args([
                "compile",
                src.to_str().unwrap(),
                "--dialect",
                name,
                "--ddl",
                ddl.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected failure for dialect `{name}`");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("unknown dialect `{name}`")),
            "dialect `{name}` stderr: {stderr}"
        );
        assert!(
            stderr.contains("mariadb, mysql, postgres, sqlite"),
            "expected sorted built-ins for `{name}`, got: {stderr}"
        );
    }
}

#[test]
fn registry_rpcqlc_shadowing_builtins_arbitrary_names_and_mysql_vs_mariadb() {
    let dir = TempDir::new("reg_shadow");
    let ddl = dir.path().join("s.sql");
    let src = dir.path().join("q.rpcql");
    write_file(&ddl, "-- ignored by shadow driver\n");
    write_file(
        &src,
        "import schema::items;\nquery q() { items.map(\\i -> { t: custom_shadow_fn(i.title) }) }\n",
    );

    for dialect_name in ["sqlite", "postgres", "mysql", "mariadb", "My-Custom_DB2"] {
        let mut info = minimal_info_json(dialect_name);
        info["scalar_fns"] = json!([{
            "name": "custom_shadow_fn",
            "sig": {"params": [{"Scalar": "text"}], "ret": {"Scalar": "text"}},
        }]);
        let log_path = dir.path().join(format!("{dialect_name}.log"));
        let drv = write_fixture_driver(
            dir.path(),
            &format!("shadow_{dialect_name}.py"),
            json!({
                "info": info,
                "load_ddl": simple_items_catalog(),
            }),
            Some(&log_path),
            None,
        );
        let out = Command::new(rpcqlc_bin())
            .args([
                "compile",
                src.to_str().unwrap(),
                "--dialect",
                dialect_name,
                "--backend",
                drv.to_str().unwrap(),
                "--ddl",
                ddl.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "shadow `{dialect_name}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let iface: InterfaceSchema = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(iface.dialect, dialect_name);
        assert!(!read_jsonl_log(&log_path).is_empty());
    }

    // Built-in mysql vs mariadb differ on lock_for_share(nowait) during compile.
    let real_ddl = dir.path().join("real.sql");
    let lock_src = dir.path().join("lock.rpcql");
    write_file(&real_ddl, "CREATE TABLE items (id INT PRIMARY KEY);");
    write_file(
        &lock_src,
        "import schema::items;\nquery q() { items.map(\\i -> { id: i.id }).lock_for_share(nowait) }\n",
    );
    let mysql_out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            lock_src.to_str().unwrap(),
            "--dialect",
            "mysql",
            "--ddl",
            real_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(mysql_out.status.success(), "{}", String::from_utf8_lossy(&mysql_out.stderr));
    let mariadb_out = Command::new(rpcqlc_bin())
        .args([
            "compile",
            lock_src.to_str().unwrap(),
            "--dialect",
            "mariadb",
            "--ddl",
            real_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!mariadb_out.status.success());
}

#[test]
fn registry_rpcql_toml_custom_dialect_relative_path_override_and_shadowing() {
    let Some(rpcql) = sibling_rpcql_bin() else {
        eprintln!("skipping rpcql.toml e2e test: sibling `rpcql` binary is not built");
        return;
    };
    let dir = TempDir::new("reg_toml");
    let project = dir.path().join("proj");
    let other_cwd = dir.path().join("elsewhere");
    let drivers = project.join("drivers");
    fs::create_dir_all(&drivers).unwrap();
    fs::create_dir_all(&other_cwd).unwrap();

    let mut custom_info = minimal_info_json("duckmock");
    custom_info["scalar_fns"] = json!([{
        "name": "quack",
        "sig": {"params": [{"Scalar": "text"}], "ret": {"Scalar": "text"}},
    }]);
    let log_path = dir.path().join("duck.log");
    let _drv = write_fixture_driver(
        &drivers,
        "duck.py",
        json!({
            "info": custom_info,
            "load_ddl": simple_items_catalog(),
        }),
        Some(&log_path),
        None,
    );
    write_file(&project.join("schema.sql"), "-- custom\n");
    write_file(
        &project.join("rpcql/queries.rpcql"),
        "import schema::items;\nquery q() { items.map(\\i -> { s: quack(i.title) }) }\n",
    );
    write_file(
        &project.join("rpcql.toml"),
        "dialect = \"duckmock\"\nbackend = \"drivers/duck.py\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );

    // Invoke rpcql from a different cwd via --config; relative backend resolves against rpcql.toml.
    let out = Command::new(&rpcql)
        .current_dir(&other_cwd)
        .args([
            "--config",
            project.join("rpcql.toml").to_str().unwrap(),
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "check",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!read_jsonl_log(&log_path).is_empty());

    // CLI --backend overrides broken backend path in rpcql.toml.
    write_file(
        &project.join("rpcql.toml"),
        "dialect = \"duckmock\"\nbackend = \"drivers/missing.py\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let override_out = Command::new(&rpcql)
        .current_dir(&project)
        .args([
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--backend",
            drivers.join("duck.py").to_str().unwrap(),
            "check",
        ])
        .output()
        .unwrap();
    assert!(
        override_out.status.success(),
        "{}",
        String::from_utf8_lossy(&override_out.stderr)
    );

    // Shadowing built-in sqlite via rpcql.toml backend.
    let mut sqlite_info = minimal_info_json("sqlite");
    sqlite_info["scalar_fns"] = json!([{
        "name": "quack",
        "sig": {"params": [{"Scalar": "text"}], "ret": {"Scalar": "text"}},
    }]);
    let _sq_drv = write_fixture_driver(
        &drivers,
        "sqlite_shadow.py",
        json!({
            "info": sqlite_info,
            "load_ddl": simple_items_catalog(),
        }),
        None,
        None,
    );
    write_file(
        &project.join("rpcql.toml"),
        "dialect = \"sqlite\"\nbackend = \"drivers/sqlite_shadow.py\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let shadow_out = Command::new(&rpcql)
        .current_dir(&project)
        .args(["--rpcqlc", rpcqlc_bin().to_str().unwrap(), "check"])
        .output()
        .unwrap();
    assert!(
        shadow_out.status.success(),
        "{}",
        String::from_utf8_lossy(&shadow_out.stderr)
    );

    // Unknown dialect and wrong-case built-in without backend both fail.
    for bad_dialect in ["duckmock", "SQLITE", "MariaDB"] {
        write_file(
            &project.join("rpcql.toml"),
            &format!(
                "dialect = \"{bad_dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n"
            ),
        );
        let bad_out = Command::new(&rpcql)
            .current_dir(&project)
            .args(["--rpcqlc", rpcqlc_bin().to_str().unwrap(), "check"])
            .output()
            .unwrap();
        assert!(!bad_out.status.success(), "expected failure for `{bad_dialect}`");
        let stderr = String::from_utf8_lossy(&bad_out.stderr);
        assert!(
            stderr.contains(&format!("unknown dialect `{bad_dialect}`")),
            "stderr: {stderr}"
        );
    }
}

// Known bugs found during interaction testing (verified failing under --ignored)

#[test]
fn bug_subprocess_load_ddl_rejects_mismatched_catalog_format_version() {
    let dir = TempDir::new("bug_cat_ver");
    let drv = write_fixture_driver(
        dir.path(),
        "bad_cat_ver.py",
        json!({
            "info": minimal_info_json("x"),
            "load_ddl": { "format_version": 999, "tables": {} },
        }),
        None,
        None,
    );
    let backend = spawn_backend("x", &drv).unwrap();
    let res = backend.dialect().load_schema_ddl("");
    assert!(
        res.is_err(),
        "expected format_version mismatch error, got Ok({:?}) (FORMAT_VERSION={FORMAT_VERSION})",
        res.unwrap()
    );
}

#[test]
fn subprocess_can_cast_parity_with_postgres_and_caches_rpc() {
    let dir = TempDir::new("bug_pg_cast");
    let log_path = dir.path().join("rpc.jsonl");
    let drv = write_fixture_driver(
        dir.path(),
        "pg_cast.py",
        json!({
            "info": dialect_info_json(&PgDialect),
            "can_cast": can_cast_map_json(&PgDialect),
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("postgres", &drv).unwrap();
    let d = backend.dialect();
    let uuid = ScalarType::new("uuid");
    let int = ScalarType::new("int");
    let text = ScalarType::new("text");
    let bogus = ScalarType::new("bogus");
    assert!(!PgDialect.can_cast(&uuid, &int));
    assert_eq!(d.can_cast(&uuid, &int), PgDialect.can_cast(&uuid, &int));
    // Repeated calls for the same pair must hit the session cache (only 1 RPC sent).
    assert_eq!(d.can_cast(&uuid, &int), false);
    assert_eq!(d.can_cast(&uuid, &int), false);
    assert!(d.can_cast(&int, &text));
    assert!(d.can_cast(&int, &text));
    // Unknown scalar short-circuits without sending an RPC.
    assert!(!d.can_cast(&bogus, &int));
    assert!(!d.can_cast(&bogus, &bogus));

    let log = read_jsonl_log(&log_path);
    let cast_calls: Vec<_> = log
        .iter()
        .filter(|e| e["method"] == "can_cast")
        .collect();
    assert_eq!(cast_calls.len(), 2, "expected 2 cached can_cast RPCs, got: {cast_calls:?}");
    let uuid_int_calls = cast_calls
        .iter()
        .filter(|e| e["params"]["from"] == "uuid" && e["params"]["to"] == "int")
        .count();
    assert_eq!(uuid_int_calls, 1, "expected 1 can_cast(uuid, int) RPC, got: {cast_calls:?}");
}

#[test]
fn bug_subprocess_can_cast_rejects_unknown_identical_scalar() {
    let dir = TempDir::new("bug_unk_cast");
    let drv = write_fixture_driver(
        dir.path(),
        "unk_cast.py",
        json!({ "info": minimal_info_json("x") }),
        None,
        None,
    );
    let backend = spawn_backend("x", &drv).unwrap();
    let bogus = ScalarType::new("bogus_type");
    assert!(!PgDialect.can_cast(&bogus, &bogus));
    assert!(
        !backend.dialect().can_cast(&bogus, &bogus),
        "expected can_cast(bogus_type, bogus_type) to return false for unknown scalar"
    );
}

#[test]
fn bug_subprocess_drop_allows_graceful_shutdown_before_kill() {
    let dir = TempDir::new("bug_shutdown");
    let marker = dir.path().join("shutdown_done");
    let info_line = serde_json::to_string(&json!({
        "id": 1,
        "ok": true,
        "result": minimal_info_json("graceful"),
    }))
    .unwrap();
    let drv = dir.path().join("graceful.py");
    write_executable(
        &drv,
        &format!(
            r#"#!/usr/bin/env python3
import json, sys, time
for raw in sys.stdin:
    req = json.loads(raw)
    if req["method"] == "info":
        sys.stdout.write({info:?} + "\n")
        sys.stdout.flush()
    elif req["method"] == "shutdown":
        time.sleep(0.15)
        with open({marker:?}, "w", encoding="utf-8") as f:
            f.write("ok")
        sys.stdout.write(json.dumps({{"id": req["id"], "ok": True, "result": {{}}}}) + "\n")
        sys.stdout.flush()
        break
"#,
            info = info_line,
            marker = marker.to_string_lossy(),
        ),
    );
    let backend = spawn_backend("graceful", &drv).unwrap();
    drop(backend);
    assert!(
        marker.exists(),
        "expected child process to finish handling `shutdown` before being killed"
    );
}

#[test]
fn subprocess_lower_mod_short_circuits_noop_without_rpc() {
    let dir = TempDir::new("noop_short_circuit");
    let cat = simple_items_catalog();
    let src = r#"
modify noop_count() -> mod int { mod::noop }
modify noop_first() -> mod First<{ id: int }> { mod::noop }
"#;
    let compiled = compile_with_loader(src, &NoopModuleLoader, &cat, &SqliteDialect).unwrap();
    let interp = Interpreter::new(&compiled.module, &SqliteRuntime);
    let count_out = interp.eval_modify("noop_count", vec![]).unwrap();
    let first_out = interp.eval_modify("noop_first", vec![]).unwrap();

    for (label, extra) in [
        ("omit", json!({})),
        (
            "error",
            json!({ "lower_mod": { "__error__": "lower_mod must not be called for noop" } }),
        ),
    ] {
        let log_path = dir.path().join(format!("{label}.jsonl"));
        let mut responses = serde_json::Map::new();
        responses.insert("info".to_string(), dialect_info_json(&SqliteDialect));
        for (k, v) in extra.as_object().unwrap() {
            responses.insert(k.clone(), v.clone());
        }
        let drv = write_fixture_driver(
            dir.path(),
            &format!("drv_{label}.py"),
            JsonValue::Object(responses),
            Some(&log_path),
            None,
        );
        let backend = spawn_backend("sqlite", &drv).unwrap();
        let sub = backend.dialect();

        assert_eq!(sub.lower_mod_to_sql(&ModPlan::noop(), &[]).unwrap(), None);
        assert_eq!(sub.lower_mod_to_sql(&count_out.plan, &[]).unwrap(), None);
        assert_eq!(sub.lower_mod_to_sql(&first_out.plan, &[]).unwrap(), None);
        drop(backend);

        let log = read_jsonl_log(&log_path);
        let lower_mod_calls: Vec<_> = log
            .iter()
            .filter(|e| e["method"] == "lower_mod")
            .collect();
        assert!(
            lower_mod_calls.is_empty(),
            "{label}: expected 0 lower_mod RPCs for ModPlanKind::Noop, got: {lower_mod_calls:?}"
        );
    }
}

#[test]
fn subprocess_lower_mod_serializes_returning_cardinality() {
    let dir = TempDir::new("returning_cardinality");
    let cat = simple_items_catalog();
    let src = r#"
import schema::items;

modify ins_many(id: int, title: text) {
    items.insert({ id, title }).returning(\r -> { r.id, r.title })
}

modify ins_first(id: int, title: text) {
    items.insert({ id, title }).returning(\r -> { r.id, r.title }).first()
}

modify ins_one(id: int, title: text) {
    items.insert({ id, title }).returning(\r -> { r.id, r.title }).one()
}
"#;
    let compiled = compile_with_loader(src, &NoopModuleLoader, &cat, &SqliteDialect).unwrap();
    let interp = Interpreter::new(&compiled.module, &SqliteRuntime);
    let args = || {
        vec![
            Value::Scalar(SqliteScalar::Int(1)),
            Value::Scalar(SqliteScalar::Text("alpha".to_string())),
        ]
    };
    let many = interp.eval_modify("ins_many", args()).unwrap();
    let first = interp.eval_modify("ins_first", args()).unwrap();
    let one = interp.eval_modify("ins_one", args()).unwrap();

    assert_eq!(
        many.plan.returning.as_ref().unwrap().cardinality,
        RowCardinality::Many
    );
    assert_eq!(
        first.plan.returning.as_ref().unwrap().cardinality,
        RowCardinality::Optional
    );
    assert_eq!(
        one.plan.returning.as_ref().unwrap().cardinality,
        RowCardinality::One
    );

    let many_shapes: Vec<ParamShape> = many.params.iter().map(ParamShape::from_value).collect();
    let first_shapes: Vec<ParamShape> = first.params.iter().map(ParamShape::from_value).collect();
    let one_shapes: Vec<ParamShape> = one.params.iter().map(ParamShape::from_value).collect();
    let expected_many = SqliteDialect
        .lower_mod_to_sql(&many.plan, &many_shapes)
        .unwrap()
        .unwrap();
    let expected_first = SqliteDialect
        .lower_mod_to_sql(&first.plan, &first_shapes)
        .unwrap()
        .unwrap();
    let expected_one = SqliteDialect
        .lower_mod_to_sql(&one.plan, &one_shapes)
        .unwrap()
        .unwrap();
    for sql in [&expected_many.sql, &expected_first.sql, &expected_one.sql] {
        assert!(sql.contains("RETURNING"), "{sql}");
        assert!(!sql.to_ascii_uppercase().contains("LIMIT"), "{sql}");
    }

    let log_path = dir.path().join("cardinality.jsonl");
    let drv = write_fixture_driver(
        dir.path(),
        "drv_card.py",
        json!({
            "info": dialect_info_json(&SqliteDialect),
            "lower_mod": {
                "__queue__": true,
                "items": [expected_many, expected_first, expected_one],
            }
        }),
        Some(&log_path),
        None,
    );
    let backend = spawn_backend("sqlite", &drv).unwrap();
    let sub = backend.dialect();

    assert_eq!(
        sub.lower_mod_to_sql(&many.plan, &many_shapes).unwrap(),
        Some(expected_many)
    );
    assert_eq!(
        sub.lower_mod_to_sql(&first.plan, &first_shapes).unwrap(),
        Some(expected_first)
    );
    assert_eq!(
        sub.lower_mod_to_sql(&one.plan, &one_shapes).unwrap(),
        Some(expected_one)
    );
    drop(backend);

    let log = read_jsonl_log(&log_path);
    let calls: Vec<_> = log
        .iter()
        .filter(|e| e["method"] == "lower_mod")
        .collect();
    assert_eq!(calls.len(), 3, "{calls:?}");
    let many_ret = calls[0]["params"]["plan"]["returning"].as_object().unwrap();
    assert!(
        !many_ret.contains_key("cardinality"),
        "expected `cardinality` omitted for Many, got: {many_ret:?}"
    );
    assert_eq!(
        calls[1]["params"]["plan"]["returning"]["cardinality"],
        json!("optional")
    );
    assert_eq!(
        calls[2]["params"]["plan"]["returning"]["cardinality"],
        json!("one")
    );
}

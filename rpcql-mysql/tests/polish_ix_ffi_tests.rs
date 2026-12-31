use rpcql_compiler::compile;
use rpcql_core::{Catalog, CompiledModule, Dialect, FORMAT_VERSION};
use rpcql_mysql::ffi::{
    RpcqlMysqlModule, rpcql_mysql_introspect_sql, rpcql_mysql_module_free,
    rpcql_mysql_module_load, rpcql_mysql_plan_mod_json, rpcql_mysql_plan_query_json,
    rpcql_mysql_plan_query_value_json, rpcql_mysql_string_free, rpcql_mysql_verify_schema_json,
};
use rpcql_mysql::{
    MYSQL_INTROSPECT_SQL, MariadbDialect, MysqlDialect, MysqlParamJson, PlannedQueryValueJson,
    PlannedSqlJson, REL_SLOT_KEY,
};
use serde_json::json;
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};
use std::ptr;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rpcql-mysql lives under workspace root")
        .to_path_buf()
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn compile_for(dialect: &dyn Dialect, ddl: &str, src: &str) -> CompiledModule {
    let cat: Catalog = dialect
        .load_schema_ddl(ddl)
        .unwrap_or_else(|e| panic!("DDL load failed: {e}"));
    compile(src, &cat, dialect)
        .unwrap_or_else(|errs| {
            panic!(
                "compile failed:\n{}",
                errs.iter()
                    .map(|e| e.format(src))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .module
}

unsafe fn take_c_string(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { rpcql_mysql_string_free(p) };
    Some(s)
}

fn load_module_ffi(module: &CompiledModule) -> *mut RpcqlMysqlModule {
    let raw = CString::new(serde_json::to_string(module).unwrap()).unwrap();
    let mut handle: *mut RpcqlMysqlModule = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();
    let rc = unsafe { rpcql_mysql_module_load(raw.as_ptr(), &mut handle, &mut err) };
    let err_msg = unsafe { take_c_string(err) };
    assert_eq!(rc, 0, "module_load failed: {err_msg:?}");
    assert!(!handle.is_null());
    handle
}

fn count_unquoted_qmarks(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_backtick = false;
    let mut count = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_backtick {
            if b == b'`' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'`' => in_backtick = true,
                b'?' => count += 1,
                _ => {}
            }
        }
        i += 1;
    }
    count
}

fn slice_balanced_parens(src: &str, open_idx: usize) -> &str {
    let mut depth = 0usize;
    for (off, b) in src.as_bytes()[open_idx..].iter().enumerate() {
        match *b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open_idx + 1..open_idx + off];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced parens");
}

fn count_c_params(inner: &str) -> usize {
    let t = inner.trim();
    if t.is_empty() || t == "void" {
        return 0;
    }
    t.split(',').filter(|s| !s.trim().is_empty()).count()
}

const EXPECTED_SYMBOLS: &[(&str, usize, &str)] = &[
    ("rpcql_mysql_module_load", 3, "c_int"),
    ("rpcql_mysql_module_free", 1, "void"),
    ("rpcql_mysql_plan_query_json", 5, "c_int"),
    ("rpcql_mysql_plan_query_value_json", 5, "c_int"),
    ("rpcql_mysql_plan_mod_json", 5, "c_int"),
    ("rpcql_mysql_verify_schema_json", 3, "c_int"),
    ("rpcql_mysql_introspect_sql", 0, "c_str"),
    ("rpcql_mysql_string_free", 1, "void"),
];

#[test]
fn c_header_and_rust_ffi_exports_and_crate_types_match() {
    let header = read_repo_file("rpcql-mysql/include/rpcql_mysql.h");
    let ffi_rs = read_repo_file("rpcql-mysql/src/ffi.rs");
    let cargo_toml = read_repo_file("rpcql-mysql/Cargo.toml");

    assert!(cargo_toml.contains("\"cdylib\""));
    assert!(cargo_toml.contains("\"staticlib\""));
    assert!(cargo_toml.contains("\"rlib\""));
    assert!(header.contains("extern \"C\""));
    assert!(header.contains("typedef struct RpcqlMysqlModule RpcqlMysqlModule;"));

    for &(sym, arity, ret_kind) in EXPECTED_SYMBOLS {
        let rust_marker = format!("extern \"C\" fn {sym}(");
        let r_idx = ffi_rs
            .find(&rust_marker)
            .unwrap_or_else(|| panic!("missing Rust FFI export `{sym}`"));
        let r_params = slice_balanced_parens(&ffi_rs, r_idx + rust_marker.len() - 1);
        assert_eq!(count_c_params(r_params), arity, "Rust arity mismatch for {sym}");

        let expected_decl_prefix = match ret_kind {
            "c_int" => format!("\nint {sym}("),
            "void" => format!("\nvoid {sym}("),
            "c_str" => format!("\nconst char *{sym}("),
            _ => unreachable!(),
        };
        let h_decl_idx = header
            .find(&expected_decl_prefix)
            .unwrap_or_else(|| panic!("missing C header declaration `{}`", expected_decl_prefix.trim()));
        let h_open = h_decl_idx + expected_decl_prefix.len() - 1;
        let h_params = slice_balanced_parens(&header, h_open);
        assert_eq!(count_c_params(h_params), arity, "C header arity mismatch for {sym}");
    }

    // Ensure no undocumented `rpcql_mysql_*` export was added to ffi.rs.
    let export_count = ffi_rs.matches("#[unsafe(no_mangle)]").count();
    assert_eq!(
        export_count,
        EXPECTED_SYMBOLS.len(),
        "expected {} no_mangle exports in ffi.rs, found {export_count}",
        EXPECTED_SYMBOLS.len()
    );

    // Ensure header documents all 12 wire param kinds.
    for kind in [
        "`null`",
        "`bool`",
        "`int`",
        "`float8`",
        "`numeric`",
        "`text`",
        "`blob`",
        "`datetime`",
        "`timestamp`",
        "`date`",
        "`time`",
        "`json`",
    ] {
        assert!(header.contains(kind), "header missing param kind {kind}");
    }
}

#[test]
fn language_ffi_wrappers_match_c_abi_symbols_and_column_schema() {
    let go_src = read_repo_file("go/rpcqlmysql/rpcqlmysql.go");
    let py_src = read_repo_file("python/rpcqlmysql/rpcqlmysql/__init__.py");
    let node_c = read_repo_file("node/rpcqlmysql/src/addon.c");
    let node_mjs = read_repo_file("node/rpcqlmysql/index.mjs");
    let node_dts = read_repo_file("node/rpcqlmysql/index.d.ts");
    let node_pkg = read_repo_file("node/rpcqlmysql/package.json");
    let node_gyp = read_repo_file("node/rpcqlmysql/binding.gyp");
    let java_src = read_repo_file("java/rpcqlmysql/src/main/java/rpcqlmysql/Planner.java");

    // Go wrapper
    assert!(go_src.contains("#include \"rpcql_mysql.h\""));
    for &(sym, _, _) in EXPECTED_SYMBOLS {
        if sym == "rpcql_mysql_module_free" {
            continue;
        }
        assert!(go_src.contains(&format!("C.{sym}(")), "Go wrapper missing {sym}");
    }
    for tag in [
        "`json:\"table\"`",
        "`json:\"column\"`",
        "`json:\"data_type\"`",
        "`json:\"column_type\"`",
        "`json:\"not_null\"`",
    ] {
        assert!(go_src.contains(tag), "Go ColumnInfo missing {tag}");
    }

    // Python ctypes wrapper
    for &(sym, arity, ret_kind) in EXPECTED_SYMBOLS {
        let arg_marker = format!("lib.{sym}.argtypes = [");
        let a_idx = py_src
            .find(&arg_marker)
            .unwrap_or_else(|| panic!("Python wrapper missing argtypes for {sym}"));
        let rest = &py_src[a_idx + arg_marker.len()..];
        let close = rest.find(']').unwrap();
        assert_eq!(
            count_c_params(&rest[..close]),
            arity,
            "Python argtypes count mismatch for {sym}"
        );
        let expected_res = match ret_kind {
            "c_int" => "c_int",
            "void" => "None",
            "c_str" => "c_char_p",
            _ => unreachable!(),
        };
        assert!(
            py_src.contains(&format!("lib.{sym}.restype = {expected_res}")),
            "Python restype mismatch for {sym}"
        );
    }

    // Node N-API wrapper
    assert!(node_c.contains("#include \"rpcql_mysql.h\""));
    assert!(node_c.contains("rpcql_mysql_module_free"));
    assert!(node_c.contains("rpcql_mysql_string_free"));
    assert!(node_gyp.contains("../../rpcql-mysql/include"));
    assert!(node_gyp.contains("-lrpcql_mysql"));
    assert!(node_pkg.contains("\"./index.d.ts\""));
    assert!(node_pkg.contains("\"./index.mjs\""));
    for js_fn in [
        "introspectSql",
        "planQuery",
        "planQueryValue",
        "planMod",
        "verifySchema",
    ] {
        assert!(node_mjs.contains(&format!("export function {js_fn}(")));
        assert!(node_dts.contains(&format!("export declare function {js_fn}(")));
    }

    // Java FFM wrapper
    for &(sym, arity, ret_kind) in EXPECTED_SYMBOLS {
        if sym == "rpcql_mysql_module_free" {
            continue;
        }
        let marker = format!("\"{sym}\"");
        let j_idx = java_src
            .find(&marker)
            .unwrap_or_else(|| panic!("Java wrapper missing symbol {sym}"));
        let desc_idx = java_src[j_idx..].find("FunctionDescriptor.").unwrap() + j_idx;
        let open = java_src[desc_idx..].find('(').unwrap() + desc_idx;
        let inner = slice_balanced_parens(&java_src, open);
        let items = count_c_params(inner);
        if ret_kind == "void" {
            assert!(java_src[desc_idx..open].contains("ofVoid"));
            assert_eq!(items, arity, "Java descriptor arity mismatch for {sym}");
        } else {
            // FunctionDescriptor.of(returnLayout, argLayouts...)
            assert_eq!(items, arity + 1, "Java descriptor arity mismatch for {sym}");
        }
    }
}

#[test]
fn ffi_emits_all_twelve_param_kinds_with_exact_wire_shapes_for_mysql_and_mariadb() {
    let ddl = r#"
CREATE TABLE t (
    id BIGINT PRIMARY KEY,
    opt INT,
    b TINYINT(1) NOT NULL,
    i BIGINT NOT NULL,
    f DOUBLE NOT NULL,
    num DECIMAL(10, 2) NOT NULL,
    txt TEXT NOT NULL,
    bl BLOB NOT NULL,
    dt DATETIME NOT NULL,
    ts TIMESTAMP NOT NULL,
    d DATE NOT NULL,
    tm TIME NOT NULL,
    js JSON NOT NULL
);
"#;
    let src = r#"
import schema::t;
query all_kinds(
    opt: Maybe<int>,
    b: bool,
    i: int,
    f: float8,
    num: numeric,
    txt: text,
    bl: blob,
    dt: datetime,
    ts: timestamp,
    d: date,
    tm: time,
    js: json,
) {
    t.filter(\r ->
        (r.opt == opt || is_unknown(opt))
        && r.b == b
        && r.i == i
        && r.f == f
        && r.num == num
        && r.txt == txt
        && r.bl == bl
        && r.dt == dt
        && r.ts == ts
        && r.d == d
        && r.tm == tm
        && r.txt != "literal ? and 'quote'"
    ).map(\r -> { id: r.id, js_out: js })
}
"#;
    let args = CString::new(
        json!([
            null,
            true,
            -42,
            3.25,
            "19.95",
            "hello\0world\\café",
            "\\x00ff01",
            "2026-01-02 03:04:05",
            "2026-01-02 03:04:05",
            "2026-01-02",
            "03:04:05",
            "{\"k\":1}",
        ])
        .to_string(),
    )
    .unwrap();
    let qname = CString::new("all_kinds").unwrap();

    for dialect in [&MysqlDialect as &dyn Dialect, &MariadbDialect as &dyn Dialect] {
        let module = compile_for(dialect, ddl, src);
        let handle = load_module_ffi(&module);
        let mut out_plan: *mut c_char = ptr::null_mut();
        let mut out_err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_mysql_plan_query_json(
                handle,
                qname.as_ptr(),
                args.as_ptr(),
                &mut out_plan,
                &mut out_err,
            )
        };
        let err = unsafe { take_c_string(out_err) };
        let plan_str = unsafe { take_c_string(out_plan) };
        unsafe { rpcql_mysql_module_free(handle) };

        assert_eq!(rc, 0, "dialect {}: {err:?}", dialect.name());
        let raw_str = plan_str.unwrap();
        let raw_json: serde_json::Value = serde_json::from_str(&raw_str).unwrap();
        let wire: PlannedSqlJson = serde_json::from_value(raw_json.clone()).unwrap();

        assert_eq!(
            count_unquoted_qmarks(&wire.sql),
            wire.params.len(),
            "placeholder count != param count for {}",
            dialect.name()
        );

        let raw_params = raw_json["params"].as_array().unwrap();
        // First two params are `opt` (null); verify `"value"` key is omitted on null.
        assert_eq!(raw_params[0], json!({"kind": "null"}));
        assert!(wire.params.contains(&MysqlParamJson::Bool { value: true }));
        assert!(wire.params.contains(&MysqlParamJson::Int { value: -42 }));
        assert!(wire.params.contains(&MysqlParamJson::Float8 { value: 3.25 }));
        assert!(wire.params.contains(&MysqlParamJson::Numeric {
            value: "19.95".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Text {
            value: "hello\0world\\café".to_string()
        }));
        // 0x00 0xff 0x01 in standard base64 is "AP8B".
        assert!(wire.params.contains(&MysqlParamJson::Blob {
            value: "AP8B".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Datetime {
            value: "2026-01-02 03:04:05".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Timestamp {
            value: "2026-01-02 03:04:05".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Date {
            value: "2026-01-02".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Time {
            value: "03:04:05".to_string()
        }));
        assert!(wire.params.contains(&MysqlParamJson::Json {
            value: "{\"k\":1}".to_string()
        }));

        // Verify all non-null, non-bool/int/float8 kinds have string values (required by Go/Java decoders).
        for p in raw_params {
            match p["kind"].as_str().unwrap() {
                "null" => assert!(p.get("value").is_none()),
                "bool" => assert!(p["value"].is_boolean()),
                "int" => assert!(p["value"].is_i64()),
                "float8" => assert!(p["value"].is_f64()),
                "numeric" | "text" | "blob" | "datetime" | "timestamp" | "date" | "time"
                | "json" => assert!(p["value"].is_string(), "expected string for {p}"),
                other => panic!("unexpected wire param kind `{other}`"),
            }
        }
    }
}

#[test]
fn ffi_mysql_vs_mariadb_flavor_parity_for_locking_and_self_ref_mods() {
    let ddl = "CREATE TABLE jobs (id BIGINT AUTO_INCREMENT PRIMARY KEY, parent_id BIGINT);";
    let src = r#"
import schema::jobs;
struct NewJob { parent_id: Maybe<int> }
query q_share() { jobs.map(\j -> { id: j.id }).lock_for_share() }
query q_upd_skip() { jobs.map(\j -> { id: j.id }).lock_for_update(skip_locked) }
modify del_self() {
    jobs.filter_join(jobs, \(a, b) -> a.parent_id == b.id).delete()
}
modify bulk_ins(rows: List<NewJob>) {
    jobs.insert(rows)
}
"#;
    let empty = CString::new("[]").unwrap();

    for (dialect, expect_share, expect_no_merge) in [
        (&MysqlDialect as &dyn Dialect, "FOR SHARE", true),
        (&MariadbDialect as &dyn Dialect, "LOCK IN SHARE MODE", false),
    ] {
        let module = compile_for(dialect, ddl, src);
        let handle = load_module_ffi(&module);

        let plan_q = |name: &str| -> String {
            let cn = CString::new(name).unwrap();
            let mut out: *mut c_char = ptr::null_mut();
            let mut err: *mut c_char = ptr::null_mut();
            let rc = unsafe {
                rpcql_mysql_plan_query_json(handle, cn.as_ptr(), empty.as_ptr(), &mut out, &mut err)
            };
            let _ = unsafe { take_c_string(err) };
            assert_eq!(rc, 0);
            let w: PlannedSqlJson =
                serde_json::from_str(&unsafe { take_c_string(out) }.unwrap()).unwrap();
            w.sql
        };

        assert!(plan_q("q_share").ends_with(expect_share));
        assert!(plan_q("q_upd_skip").ends_with("FOR UPDATE SKIP LOCKED"));

        let del_name = CString::new("del_self").unwrap();
        let mut out: *mut c_char = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_mysql_plan_mod_json(handle, del_name.as_ptr(), empty.as_ptr(), &mut out, &mut err)
        };
        let _ = unsafe { take_c_string(err) };
        assert_eq!(rc, 0);
        let w: PlannedSqlJson =
            serde_json::from_str(&unsafe { take_c_string(out) }.unwrap()).unwrap();
        assert_eq!(w.sql.contains("/*+ NO_MERGE("), expect_no_merge);

        // Empty bulk insert returns JSON "null".
        let bulk_name = CString::new("bulk_ins").unwrap();
        let bulk_args = CString::new("[[]]").unwrap();
        let rc = unsafe {
            rpcql_mysql_plan_mod_json(
                handle,
                bulk_name.as_ptr(),
                bulk_args.as_ptr(),
                &mut out,
                &mut err,
            )
        };
        let _ = unsafe { take_c_string(err) };
        assert_eq!(rc, 0);
        assert_eq!(unsafe { take_c_string(out) }.as_deref(), Some("null"));

        unsafe { rpcql_mysql_module_free(handle) };
    }
}

#[test]
fn ffi_invalid_utf8_stale_out_pointers_and_null_out_err_are_safe() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "import schema::t;\nquery q() { t.map(\\r -> { id: r.id }) }\nmodify m() { t.filter(\\_ -> true).delete() }\n";
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module);

    let bad_utf8: [c_char; 3] = [0xffu8 as c_char, 0xfeu8 as c_char, 0];
    let ok_name = CString::new("q").unwrap();
    let ok_args = CString::new("[]").unwrap();

    // Non-null sentinel pointers must be cleared to NULL on error (and never freed).
    let mut sentinel_mod = 0x10usize as *mut RpcqlMysqlModule;
    let mut sentinel_err = 0x20usize as *mut c_char;
    let rc = unsafe { rpcql_mysql_module_load(bad_utf8.as_ptr(), &mut sentinel_mod, &mut sentinel_err) };
    assert_eq!(rc, 1);
    assert!(sentinel_mod.is_null());
    let msg = unsafe { take_c_string(sentinel_err) }.unwrap();
    assert!(msg.contains("UTF-8"), "{msg}");

    let mut sentinel_plan = 0x30usize as *mut c_char;
    let mut err: *mut c_char = 0x40usize as *mut c_char;
    let rc = unsafe {
        rpcql_mysql_plan_query_json(handle, bad_utf8.as_ptr(), ok_args.as_ptr(), &mut sentinel_plan, &mut err)
    };
    assert_eq!(rc, 1);
    assert!(sentinel_plan.is_null());
    assert!(unsafe { take_c_string(err) }.unwrap().contains("UTF-8"));

    let rc = unsafe {
        rpcql_mysql_plan_query_json(handle, ok_name.as_ptr(), bad_utf8.as_ptr(), &mut sentinel_plan, &mut err)
    };
    assert_eq!(rc, 1);
    assert!(unsafe { take_c_string(err) }.unwrap().contains("UTF-8"));

    let m_name = CString::new("m").unwrap();
    let rc = unsafe {
        rpcql_mysql_plan_mod_json(handle, m_name.as_ptr(), bad_utf8.as_ptr(), &mut sentinel_plan, &mut err)
    };
    assert_eq!(rc, 1);
    assert!(unsafe { take_c_string(err) }.unwrap().contains("UTF-8"));

    let rc = unsafe { rpcql_mysql_verify_schema_json(handle, bad_utf8.as_ptr(), &mut err) };
    assert_eq!(rc, 1);
    assert!(unsafe { take_c_string(err) }.unwrap().contains("UTF-8"));

    // NULL out_err must not crash on error, and out_err must be cleared on success.
    let bad_args = CString::new("not json").unwrap();
    let rc = unsafe {
        rpcql_mysql_plan_query_json(
            handle,
            ok_name.as_ptr(),
            bad_args.as_ptr(),
            &mut sentinel_plan,
            ptr::null_mut(),
        )
    };
    assert_eq!(rc, 1);

    let mut out_plan: *mut c_char = ptr::null_mut();
    let mut stale_err = 0x50usize as *mut c_char;
    let rc = unsafe {
        rpcql_mysql_plan_query_json(handle, ok_name.as_ptr(), ok_args.as_ptr(), &mut out_plan, &mut stale_err)
    };
    assert_eq!(rc, 0);
    assert!(stale_err.is_null(), "out_err must be cleared to NULL on success");
    let _ = unsafe { take_c_string(out_plan) };

    // Freeing NULL pointers is a safe no-op.
    unsafe {
        rpcql_mysql_module_free(ptr::null_mut());
        rpcql_mysql_string_free(ptr::null_mut());
        rpcql_mysql_module_free(handle);
    }
}

#[test]
fn ffi_cross_entrypoint_mismatches_and_header_validation() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::t;
query rel_q() { t.map(\r -> { id: r.id }) }
query first_q() { t.map(\r -> { id: r.id }).first() }
query scalar_q() { 42 }
modify del_m() { t.filter(\_ -> true).delete() }
"#;
    let module = compile_for(&MysqlDialect, ddl, src);

    // Reject uppercase dialect, postgres, sqlite, wrong format_version, empty/invalid JSON.
    for (label, raw) in [
        ("empty", String::new()),
        ("invalid_json", "{".to_string()),
        ("postgres", {
            let mut m = module.clone();
            m.dialect = "postgres".to_string();
            serde_json::to_string(&m).unwrap()
        }),
        ("uppercase_mysql", {
            let mut m = module.clone();
            m.dialect = "MYSQL".to_string();
            serde_json::to_string(&m).unwrap()
        }),
        ("bad_version", {
            let mut m = module.clone();
            m.format_version = FORMAT_VERSION + 1;
            serde_json::to_string(&m).unwrap()
        }),
    ] {
        let c = CString::new(raw).unwrap();
        let mut h: *mut RpcqlMysqlModule = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();
        let rc = unsafe { rpcql_mysql_module_load(c.as_ptr(), &mut h, &mut err) };
        let _ = unsafe { take_c_string(err) };
        assert_eq!(rc, 1, "expected module_load rejection for {label}");
        assert!(h.is_null());
    }

    let handle = load_module_ffi(&module);
    let empty = CString::new("[]").unwrap();

    // plan_query_json rejects modify, First<R>, and scalar queries.
    for name in ["del_m", "first_q", "scalar_q"] {
        let cn = CString::new(name).unwrap();
        let mut out: *mut c_char = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_mysql_plan_query_json(handle, cn.as_ptr(), empty.as_ptr(), &mut out, &mut err)
        };
        let _ = unsafe { take_c_string(err) };
        assert_eq!(rc, 1, "plan_query_json should reject `{name}`");
        assert!(out.is_null());
    }

    // plan_mod_json rejects query names.
    let rel_name = CString::new("rel_q").unwrap();
    let mut out: *mut c_char = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        rpcql_mysql_plan_mod_json(handle, rel_name.as_ptr(), empty.as_ptr(), &mut out, &mut err)
    };
    let _ = unsafe { take_c_string(err) };
    assert_eq!(rc, 1);

    // plan_query_value_json accepts plain rel queries and wraps them in a single `many` slot.
    let rc = unsafe {
        rpcql_mysql_plan_query_value_json(
            handle,
            rel_name.as_ptr(),
            empty.as_ptr(),
            &mut out,
            &mut err,
        )
    };
    let _ = unsafe { take_c_string(err) };
    assert_eq!(rc, 0);
    let parsed: PlannedQueryValueJson =
        serde_json::from_str(&unsafe { take_c_string(out) }.unwrap()).unwrap();
    assert_eq!(parsed.queries.len(), 1);
    assert_eq!(parsed.template, json!({ REL_SLOT_KEY: 0 }));

    unsafe { rpcql_mysql_module_free(handle) };
}

#[test]
fn ffi_introspect_sql_is_stable_static_pointer_and_matches_constant() {
    let p1 = rpcql_mysql_introspect_sql();
    let p2 = rpcql_mysql_introspect_sql();
    assert!(!p1.is_null());
    assert_eq!(p1, p2, "introspect_sql must return the same static pointer");
    let s = unsafe { CStr::from_ptr(p1) }.to_str().unwrap();
    assert_eq!(s, MYSQL_INTROSPECT_SQL);
    for col in ["`table`", "`column`", "`data_type`", "`column_type`", "`not_null`"] {
        assert!(s.contains(col), "missing alias {col}");
    }
}

#[test]
fn ffi_non_finite_float_in_query_param_returns_error() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, f DOUBLE NOT NULL);";
    let src = "import schema::t;\nquery q() { let x = 1e308 * 2.0; t.filter(\\r -> r.f == x).map(\\r -> { id: r.id }) }\n";
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module);
    let qn = CString::new("q").unwrap();
    let args = CString::new("[]").unwrap();
    let mut out: *mut c_char = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        rpcql_mysql_plan_query_json(handle, qn.as_ptr(), args.as_ptr(), &mut out, &mut err)
    };
    let msg = unsafe { take_c_string(err) }.unwrap_or_default();
    unsafe { rpcql_mysql_module_free(handle) };
    assert_eq!(rc, 1);
    assert!(out.is_null());
    assert!(msg.contains("non-finite"), "{msg}");
}

#[test]
fn ffi_concurrent_reads_on_shared_module_handle() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, name TEXT NOT NULL);";
    let src = "import schema::t;\nquery q(n: text) { t.filter(\\r -> r.name == n).map(\\r -> { id: r.id }) }\n";
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module) as usize;

    let threads: Vec<_> = (0..4)
        .map(|tid| {
            std::thread::spawn(move || {
                let ptr = handle as *const RpcqlMysqlModule;
                let qn = CString::new("q").unwrap();
                for iter in 0..25 {
                    let args = CString::new(format!("[\"t{tid}_{iter}\"]")).unwrap();
                    let mut out: *mut c_char = ptr::null_mut();
                    let mut err: *mut c_char = ptr::null_mut();
                    let rc: c_int = unsafe {
                        rpcql_mysql_plan_query_json(ptr, qn.as_ptr(), args.as_ptr(), &mut out, &mut err)
                    };
                    let _ = unsafe { take_c_string(err) };
                    assert_eq!(rc, 0);
                    let w: PlannedSqlJson =
                        serde_json::from_str(&unsafe { take_c_string(out) }.unwrap()).unwrap();
                    assert_eq!(
                        w.params,
                        vec![MysqlParamJson::Text {
                            value: format!("t{tid}_{iter}")
                        }]
                    );
                }
            })
        })
        .collect();

    for t in threads {
        t.join().unwrap();
    }
    unsafe { rpcql_mysql_module_free(handle as *mut RpcqlMysqlModule) };
}

#[test]
#[ignore = "BUG: rpcql_mysql_plan_query_value_json silently encodes non-finite float8 (inf/NaN) as JSON null in template (runtime.rs:967), unlike plan_query_json which returns rc=1"]
fn bug_ffi_plan_query_value_rejects_non_finite_float_in_template() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "query inf_val() { 1e308 * 2.0 }\n";
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module);
    let qn = CString::new("inf_val").unwrap();
    let args = CString::new("[]").unwrap();
    let mut out: *mut c_char = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        rpcql_mysql_plan_query_value_json(handle, qn.as_ptr(), args.as_ptr(), &mut out, &mut err)
    };
    let out_str = unsafe { take_c_string(out) };
    let _ = unsafe { take_c_string(err) };
    unsafe { rpcql_mysql_module_free(handle) };
    assert_eq!(
        rc, 1,
        "expected rc=1 for non-finite float8 in plan_query_value_json, got rc={rc}, out={out_str:?}"
    );
}

#[test]
#[ignore = "BUG: python/rpcqlmysql qmark_to_pyformat skips the char after backslash inside single quotes without doubling '%', leaving '\\%' unescaped"]
fn bug_python_qmark_to_pyformat_escapes_percent_after_backslash() {
    let py_dir = repo_root().join("python/rpcqlmysql");
    let output = std::process::Command::new("python3")
        .arg("-B")
        .arg("-c")
        .arg(
            "import sys; sys.path.insert(0, sys.argv[1]); \
             from rpcqlmysql import qmark_to_pyformat; \
             print(qmark_to_pyformat(\"SELECT '\\\\%' FROM t WHERE a = ?\"), end='')",
        )
        .arg(&py_dir)
        .output()
        .expect("python3 must be available");
    assert!(
        output.status.success(),
        "python3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let got = String::from_utf8(output.stdout).unwrap();
    assert_eq!(got, "SELECT '\\%%' FROM t WHERE a = %s");
}

#[test]
#[ignore = "BUG: rpcql_mysql_plan_query_json accepts JSON bool/object/array for numeric args (runtime.rs:677) and stringifies them instead of returning rc=1"]
fn bug_ffi_numeric_arg_rejects_bool_object_array() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, price DECIMAL(10, 2) NOT NULL);";
    let src = "import schema::t;\nquery q(p: numeric) { t.filter(\\r -> r.price == p).map(\\r -> { id: r.id }) }\n";
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module);
    let qn = CString::new("q").unwrap();

    for bad in ["[true]", "[{}]", "[[]]"] {
        let args = CString::new(bad).unwrap();
        let mut out: *mut c_char = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_mysql_plan_query_json(handle, qn.as_ptr(), args.as_ptr(), &mut out, &mut err)
        };
        let out_str = unsafe { take_c_string(out) };
        let _ = unsafe { take_c_string(err) };
        assert_eq!(
            rc, 1,
            "numeric arg `{bad}` should be rejected with rc=1, got rc={rc}, out={out_str:?}"
        );
    }
    unsafe { rpcql_mysql_module_free(handle) };
}

#[test]
#[ignore = "BUG: rpcql_mysql_plan_query_json accepts {\"All\": 123} payload for a unit enum variant (runtime.rs:820) instead of returning rc=1"]
fn bug_ffi_enum_unit_variant_rejects_payload() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::t;
enum Filter { All, One(int) }
query q(f: Filter) { t.map(\r -> { id: r.id }) }
"#;
    let module = compile_for(&MysqlDialect, ddl, src);
    let handle = load_module_ffi(&module);
    let qn = CString::new("q").unwrap();
    let args = CString::new("[{\"All\": 123}]").unwrap();
    let mut out: *mut c_char = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        rpcql_mysql_plan_query_json(handle, qn.as_ptr(), args.as_ptr(), &mut out, &mut err)
    };
    let out_str = unsafe { take_c_string(out) };
    let _ = unsafe { take_c_string(err) };
    unsafe { rpcql_mysql_module_free(handle) };
    assert_eq!(
        rc, 1,
        "unit enum variant with payload should fail with rc=1, got rc={rc}, out={out_str:?}"
    );
}

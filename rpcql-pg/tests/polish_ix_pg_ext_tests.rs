use rpcql_compiler::compile;
use rpcql_core::{
    Catalog, CompiledModule, Dialect, ParamBinding, ParamShape, ParamValue, RowCardinality,
    SqlQuery, Type, FORMAT_VERSION,
};
use rpcql_interp::{Budgets, EnumTemplatePayload, Interpreter, ResultTemplate, Value};
use rpcql_pg::{
    decode_mod_args_json, decode_query_args_json, decode_value, emit_sql_wrappers,
    emit_sql_wrappers_versioned, emit_sql_wrappers_with_schema, pg_sql_type, PgDialect, PgRuntime,
    PgScalar, PG_INTROSPECT_SQL,
};
use serde_json::json;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rpcql-pg lives under workspace root")
        .to_path_buf()
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn assert_valid_pg_sql(sql: &str) {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    sqlparser::parser::Parser::parse_sql(&dialect, sql)
        .unwrap_or_else(|e| panic!("invalid PostgreSQL SQL:\n{sql}\n\nerror: {e}"));
}

fn compile_pg(ddl: &str, src: &str) -> CompiledModule {
    let cat: Catalog = PgDialect
        .load_schema_ddl(ddl)
        .unwrap_or_else(|e| panic!("DDL load failed: {e}"));
    compile(src, &cat, &PgDialect)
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

/// Extracts the dollar-quoted `payload` literal inserted into `rpcql.modules` by
/// `emit_sql_wrappers*`.
fn extract_inserted_payload(wrapper_sql: &str) -> String {
    let marker = "INSERT INTO rpcql.modules (name, content_hash, format_version, payload)\nVALUES (";
    let start = wrapper_sql
        .find(marker)
        .expect("missing INSERT INTO rpcql.modules")
        + marker.len();
    let rest = &wrapper_sql[start..];
    let tag_start = rest
        .find("$rpcql")
        .expect("missing $rpcql dollar-quote tag");
    let after_tag_start = &rest[tag_start + 1..];
    let tag_end_rel = after_tag_start
        .find('$')
        .expect("unterminated dollar-quote tag");
    let tag = &rest[tag_start..tag_start + 1 + tag_end_rel + 1];
    let body = &rest[tag_start + tag.len()..];
    let close = body
        .find(&format!("{tag}::jsonb"))
        .expect("missing closing dollar-quote tag before ::jsonb");
    body[..close].to_string()
}

/// Extracts the balanced parenthesized argument list immediately following `open_paren_idx`.
fn slice_balanced_parens(src: &str, open_paren_idx: usize) -> &str {
    let bytes = src.as_bytes();
    assert_eq!(bytes[open_paren_idx], b'(');
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    for (offset, &b) in bytes[open_paren_idx..].iter().enumerate() {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open_paren_idx + 1..open_paren_idx + offset];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced parentheses starting at byte {open_paren_idx}");
}

/// Counts top-level comma-separated items inside a Rust parameter or argument list.
fn count_top_level_items(inner: &str) -> usize {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let mut count = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;
    let mut in_str = false;
    let mut escape = false;
    let bytes = trimmed.as_bytes();
    let mut last_non_ws = 0u8;
    for &b in bytes {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            last_non_ws = b;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b',' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => count += 1,
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            last_non_ws = b;
        }
    }
    if last_non_ws == b',' {
        count -= 1;
    }
    count
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn modules_table_ddl_matches_between_codegen_and_pg_ext_bootstrap() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "import schema::t;\nquery q() { t.map(\\r -> { id: r.id }) }\n";
    let module = compile_pg(ddl, src);
    let wrappers = emit_sql_wrappers("m", &module).unwrap();
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    let extract_create_table = |s: &str| -> String {
        let start = s
            .find("CREATE TABLE IF NOT EXISTS rpcql.modules (")
            .expect("missing CREATE TABLE rpcql.modules");
        let end = s[start..].find(");").expect("missing closing );") + start + 2;
        normalize_ws(&s[start..end])
    };

    assert_eq!(
        extract_create_table(&wrappers),
        extract_create_table(&ext_src),
        "rpcql.modules DDL drifted between rpcql-pg codegen and rpcql-pg-ext bootstrap SQL"
    );
    assert!(
        ext_src.contains("CREATE SCHEMA IF NOT EXISTS rpcql;"),
        "pg-ext bootstrap must create rpcql schema"
    );
    assert!(
        ext_src.contains("bootstrap,"),
        "pg-ext rpcql.modules extension_sql must be marked bootstrap"
    );
}

#[test]
fn embedded_module_payload_roundtrips_jsonb_and_passes_pg_ext_load_checks() {
    let ddl = r#"
CREATE TYPE status AS ENUM ('ok', 'err');
CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    label TEXT NOT NULL,
    st status NOT NULL,
    score DOUBLE PRECISION NOT NULL,
    meta JSONB
);
"#;
    let src = r#"
import schema::items;

enum Mode { Fast, Exact(int) }
struct Req { mode: Mode, tag: Maybe<text> }

/// Multi-line doc with $rpcql$ and $rpcql_1$ markers.
query fetch(req: Req) {
    items
        .filter(\i -> i.label != "$rpcql$ $rpcql_1$ $$ café")
        .map(\i -> { id: i.id, st: i.st, score: i.score, meta: i.meta })
}

modify add_item(label: text, st: text, score: float8) {
    items.insert({ label: label, st: st, score: score }).returning(\i -> { id: i.id })
}
"#;
    let module = compile_pg(ddl, src);
    let expected_hash = module.content_hash().unwrap();
    let wrappers = emit_sql_wrappers("app", &module).unwrap();

    // Simulate PostgreSQL storing the dollar-quoted literal as JSONB and returning serde_json::Value.
    let payload_str = extract_inserted_payload(&wrappers);
    let jsonb_val: serde_json::Value =
        serde_json::from_str(&payload_str).expect("embedded payload must be valid JSON");

    // Mirror rpcql-pg-ext::load_module_uncached checks verbatim.
    let roundtripped: CompiledModule =
        serde_json::from_value(jsonb_val).expect("payload must deserialize to CompiledModule");
    assert_eq!(roundtripped.format_version, FORMAT_VERSION);
    assert_eq!(roundtripped.dialect, "postgres");
    assert_eq!(roundtripped.content_hash().unwrap(), expected_hash);
}

#[test]
fn pg_ext_manifest_control_and_format_version_align() {
    let pg_toml = read_repo_file("rpcql-pg-ext/Cargo.toml");
    let control = read_repo_file("rpcql-pg-ext/rpcql_pg_ext.control");
    let root_toml = read_repo_file("Cargo.toml");
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    assert!(root_toml.contains("version = \"0.0.1\""));
    assert!(pg_toml.contains("version = \"0.0.1\""));
    assert!(pg_toml.contains("crate-type = [\"cdylib\"]"));
    assert!(pg_toml.contains("rpcql-pg = { path = \"../rpcql-pg\" }"));
    assert!(pg_toml.contains("rpcql-core = { path = \"../rpcql-core\" }"));
    assert!(pg_toml.contains("rpcql-interp = { path = \"../rpcql-interp\" }"));
    assert!(control.contains("default_version = '@CARGO_VERSION@'"));
    assert!(control.contains("module_pathname = 'rpcql_pg_ext'"));
    assert!(ext_src.contains("module.format_version != FORMAT_VERSION"));
    assert!(ext_src.contains("module.dialect != \"postgres\""));
}

#[test]
fn pg_ext_extern_signatures_match_emitted_wrapper_calls() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    let expected_externs = [
        (
            "#[pg_extern(name = \"_exec\", stable)]",
            "fn rpcql_exec(",
            4usize,
            "SetOfIterator<'static, pgrx::JsonB>",
            "crate::exec_inner(module_name, content_hash, query_name, args.0, false)",
        ),
        (
            "#[pg_extern(name = \"_exec_value\", stable)]",
            "fn rpcql_exec_value(",
            4usize,
            "pgrx::JsonB",
            "crate::exec_value_inner(module_name, content_hash, query_name, args.0, false)",
        ),
        (
            "#[pg_extern(name = \"_exec_volatile\", volatile)]",
            "fn rpcql_exec_volatile(",
            4usize,
            "SetOfIterator<'static, pgrx::JsonB>",
            "crate::exec_inner(module_name, content_hash, query_name, args.0, true)",
        ),
        (
            "#[pg_extern(name = \"_exec_value_volatile\", volatile)]",
            "fn rpcql_exec_value_volatile(",
            4usize,
            "pgrx::JsonB",
            "crate::exec_value_inner(module_name, content_hash, query_name, args.0, true)",
        ),
        (
            "#[pg_extern(name = \"_exec_mod\", volatile)]",
            "fn rpcql_exec_mod(",
            4usize,
            "SetOfIterator<'static, pgrx::JsonB>",
            "crate::exec_mod_rows_inner(module_name, content_hash, mod_name, args.0)",
        ),
        (
            "#[pg_extern(name = \"_exec_mod_count\", volatile)]",
            "fn rpcql_exec_mod_count(",
            4usize,
            "i64",
            "crate::exec_mod_count_inner(module_name, content_hash, mod_name, args.0)",
        ),
    ];

    for (attr, fn_prefix, arity, ret_ty, delegate) in expected_externs {
        let attr_idx = ext_src
            .find(attr)
            .unwrap_or_else(|| panic!("missing attribute {attr}"));
        let fn_idx = ext_src[attr_idx..]
            .find(fn_prefix)
            .unwrap_or_else(|| panic!("missing {fn_prefix} after {attr}"))
            + attr_idx;
        let open_paren = fn_idx + fn_prefix.len() - 1;
        let params = slice_balanced_parens(&ext_src, open_paren);
        assert_eq!(
            count_top_level_items(params),
            arity,
            "{fn_prefix} parameter count drifted: {params}"
        );
        assert!(
            params.contains("pgrx::JsonB"),
            "{fn_prefix} must accept pgrx::JsonB args"
        );
        let after_params = &ext_src[open_paren + params.len() + 2..];
        let brace = after_params.find('{').unwrap();
        assert!(
            after_params[..brace].contains(ret_ty),
            "{fn_prefix} return type drifted: {}",
            &after_params[..brace]
        );
        let body_end = after_params[brace..]
            .find("\n    }")
            .map(|i| brace + i)
            .unwrap_or(after_params.len());
        assert!(
            after_params[brace..body_end].contains(delegate),
            "{fn_prefix} does not delegate via `{delegate}`"
        );
    }

    // Verify check_schema as well.
    assert!(ext_src.contains("#[pg_extern(name = \"check_schema\", stable)]"));
    let cs_idx = ext_src.find("fn rpcql_check_schema(").unwrap();
    let cs_params = slice_balanced_parens(&ext_src, cs_idx + "fn rpcql_check_schema".len());
    assert_eq!(count_top_level_items(cs_params), 2);
}

#[test]
fn pg_introspect_sql_columns_align_with_pg_ext_row_indices() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    // PG_INTROSPECT_SQL must project exactly 5 columns in the order read by introspect_tables.
    assert_valid_pg_sql(&PG_INTROSPECT_SQL.replace("$1", "ARRAY['users']::text[]"));
    let select_body = PG_INTROSPECT_SQL
        .strip_prefix("SELECT ")
        .expect("starts with SELECT")
        .split(" FROM ")
        .next()
        .expect("contains FROM");
    assert_eq!(count_top_level_items(select_body), 5);
    assert!(select_body.contains("AS table_name"));
    assert!(select_body.contains("AS column_name"));
    assert!(select_body.contains("AS type_name"));
    assert!(select_body.contains("AS is_enum"));
    assert!(select_body.contains("AS not_null"));
    assert!(PG_INTROSPECT_SQL.contains("ANY($1)"));

    // Confirm introspect_tables extracts columns 1..=5 with matching Rust types.
    let fn_start = ext_src.find("fn introspect_tables(").unwrap();
    let fn_end = ext_src[fn_start..].find("\nfn ").unwrap() + fn_start;
    let body = &ext_src[fn_start..fn_end];
    assert!(body.contains("DatumWithOid::from(table_names)"));
    assert!(body.contains("let table_name: String = row") && body.contains(".get(1)"));
    assert!(body.contains("let column_name: String = row") && body.contains(".get(2)"));
    assert!(body.contains("let type_name: String = row") && body.contains(".get(3)"));
    assert!(body.contains("let is_enum: bool = row") && body.contains(".get(4)"));
    assert!(body.contains("let not_null: bool = row") && body.contains(".get(5)"));
}

#[test]
fn pg_ext_guc_defaults_match_interpreter_budgets() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");
    let defaults = Budgets::default();

    let expected_gucs = [
        ("GUC_MAX_STEPS", "c\"rpcql.max_steps\"", defaults.max_steps),
        (
            "GUC_MAX_CALL_DEPTH",
            "c\"rpcql.max_call_depth\"",
            defaults.max_call_depth,
        ),
        (
            "GUC_MAX_AST_NODES",
            "c\"rpcql.max_ast_nodes\"",
            defaults.max_ast_nodes,
        ),
        (
            "GUC_MAX_ARENA_CELLS",
            "c\"rpcql.max_arena_cells\"",
            defaults.max_arena_cells,
        ),
    ];

    for (static_name, guc_name, default_val) in expected_gucs {
        let formatted_with_underscores = format_thousands(default_val);
        let needle_plain = format!("GucSetting::<i32>::new({default_val})");
        let needle_under = format!("GucSetting::<i32>::new({formatted_with_underscores})");
        assert!(
            ext_src.contains(static_name),
            "missing GUC static {static_name}"
        );
        assert!(ext_src.contains(guc_name), "missing GUC name {guc_name}");
        assert!(
            ext_src.contains(&needle_plain) || ext_src.contains(&needle_under),
            "{static_name} default drifted from Budgets::default() = {default_val}"
        );
    }
    assert!(
        ext_src.contains("..Budgets::default()"),
        "current_budgets should inherit remaining fields (e.g. max_queries) from Budgets::default()"
    );
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push('_');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[test]
fn pg_ext_row_to_json_and_cte_wrappers_produce_valid_sql() {
    let ddl = r#"
CREATE TYPE role_t AS ENUM ('admin', 'user');
CREATE TABLE users (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    role role_t NOT NULL,
    dept TEXT NOT NULL,
    score INT NOT NULL
);
CREATE TABLE bonus (
    user_id BIGINT PRIMARY KEY,
    delta INT NOT NULL
);
"#;
    let src = r#"
import schema::users;
import schema::bonus;

query cte_union() {
    let a = users.filter(\u -> u.role == "admin").map(\u -> { id: u.id, name: u.name });
    a.union_all(a).sort(:id asc)
}

query windowed() {
    users.window(partition(:dept), sort(:score desc), \u -> { id: u.id, r: rank() })
}

query locked_upd() {
    users.filter(\u -> u.id == 1).map(\u -> { id: u.id }).lock_for_update()
}

query locked_share_skip() {
    users.filter(\u -> u.id == 1).map(\u -> { id: u.id }).lock_for_share(skip_locked)
}

query locked_first() {
    users.filter(\u -> u.id == 1).map(\u -> { id: u.id }).first().lock_for_update()
}

modify ins_ret(name: text) {
    users.insert({ name: name, role: "user", dept: "eng", score: 10 }).returning(\u -> { id: u.id, role: u.role })
}

modify upd_join_ret() {
    users
        .update_from_join(bonus, \(u, b) -> u.id == b.user_id, \(u, b) -> u { score: u.score + b.delta })
        .returning(\u -> { id: u.id, score: u.score })
}

modify del_ret() {
    users.filter(\u -> u.score < 0).delete().returning(\u -> { id: u.id })
}
"#;
    let module = compile_pg(ddl, src);
    let interp = Interpreter::new(&module, &PgRuntime);

    for qname in ["cte_union", "windowed", "locked_upd", "locked_share_skip"] {
        let out = interp.eval_query(qname, vec![]).unwrap();
        let shapes: Vec<ParamShape> = out.params.iter().map(ParamShape::from_value).collect();
        let lowered: SqlQuery = PgDialect.lower_to_sql(&out.graph, &shapes).unwrap();
        // Exact wrapper used by rpcql-pg-ext::exec_inner.
        let wrapped = format!("SELECT row_to_json(_q)::jsonb FROM ({}) AS _q", lowered.sql);
        assert_valid_pg_sql(&wrapped);
    }

    let val_out = interp.eval_query_value("locked_first", vec![]).unwrap();
    assert_eq!(val_out.queries.len(), 1);
    assert_eq!(val_out.queries[0].cardinality, RowCardinality::Optional);
    assert!(val_out.queries[0].graph.row_lock.is_some());
    let shapes: Vec<ParamShape> = val_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = PgDialect
        .lower_to_sql(&val_out.queries[0].graph, &shapes)
        .unwrap();
    let wrapped = format!("SELECT row_to_json(_q)::jsonb FROM ({}) AS _q", lowered.sql);
    assert_valid_pg_sql(&wrapped);

    for (mname, args) in [
        ("ins_ret", json!(["Alice"])),
        ("upd_join_ret", json!([])),
        ("del_ret", json!([])),
    ] {
        let m = module.modifications.iter().find(|x| x.name == mname).unwrap();
        let typed = decode_mod_args_json(&module, m, &args).unwrap();
        let out = interp.eval_modify(mname, typed).unwrap();
        let shapes: Vec<ParamShape> = out.params.iter().map(ParamShape::from_value).collect();
        let lowered = rpcql_pg::sql::lower_mod_with_catalog(&out.plan, &shapes, Some(&module.schema))
            .unwrap()
            .unwrap();
        assert_valid_pg_sql(&lowered.sql);
        assert!(
            lowered.sql.contains(" RETURNING "),
            "expected RETURNING clause for exec_mod_rows_inner: {}",
            lowered.sql
        );
        // sqlparser 0.53 does not parse PG data-modifying CTEs (`WITH _m AS (INSERT/UPDATE/DELETE ...)`),
        // so verify `lowered.sql` parses cleanly and contains no leading `WITH` that would conflict
        // with `rpcql-pg-ext::exec_mod_rows_inner`'s `WITH _m AS ({sql}) SELECT row_to_json(_m)::jsonb FROM _m`.
        assert!(
            !lowered.sql.trim_start().starts_with("WITH "),
            "unexpected top-level WITH in modify SQL: {}",
            lowered.sql
        );
        if mname == "ins_ret" {
            assert!(
                lowered.sql.contains("AS \"role_t\""),
                "expected ENUM cast in INSERT: {}",
                lowered.sql
            );
        }
    }
}

#[test]
fn spi_textoid_params_always_receive_explicit_casts_in_sql_lowering() {
    let ddl = r#"
CREATE TABLE all_types (
    id BIGSERIAL PRIMARY KEY,
    b BOOLEAN,
    i BIGINT,
    f DOUBLE PRECISION,
    num NUMERIC NOT NULL,
    txt TEXT NOT NULL,
    raw BYTEA,
    u UUID NOT NULL,
    ts TIMESTAMP NOT NULL,
    tstz TIMESTAMPTZ NOT NULL,
    d DATE NOT NULL,
    tm TIME NOT NULL,
    iv INTERVAL NOT NULL,
    js JSON NOT NULL,
    jsb JSONB NOT NULL,
    ip INET NOT NULL
);
"#;
    let src = r#"
import schema::all_types;

query match_params(
    b: Maybe<bool>,
    i: Maybe<int>,
    f: Maybe<float8>,
    num: numeric,
    raw: Maybe<bytea>,
    u: uuid,
    ts: timestamp,
    tstz: timestamptz,
    d: date,
    tm: time,
    iv: interval,
    jsb: jsonb,
    ip: inet,
    uids: List<Maybe<uuid>>,
    nums: List<Maybe<numeric>>,
) {
    all_types
        .filter(\t ->
            (t.b == b || is_unknown(b))
            && (t.i == i || is_unknown(i))
            && (t.f == f || is_unknown(f))
            && t.num == num
            && (t.raw == raw || is_unknown(raw))
            && t.u == u
            && t.ts == ts
            && t.tstz == tstz
            && t.d == d
            && t.tm == tm
            && t.iv == iv
            && t.jsb == jsb
            && t.ip == ip
            && t.u in uids
            && t.num in nums
        )
        .map(\t -> { id: t.id })
}
"#;
    let module = compile_pg(ddl, src);
    let q = module.queries.iter().find(|x| x.name == "match_params").unwrap();
    let args = decode_query_args_json(
        &module,
        q,
        &json!([
            null,
            null,
            null,
            "12.34",
            null,
            "550e8400-e29b-41d4-a716-446655440000",
            "2026-01-01 00:00:00",
            "2026-01-01 00:00:00+00",
            "2026-01-01",
            "00:00:00",
            "1 day",
            {"k": 1},
            "10.0.0.1",
            [null],
            [null, "5.0"],
        ]),
    )
    .unwrap();
    let out = Interpreter::new(&module, &PgRuntime)
        .eval_query("match_params", args)
        .unwrap();
    let shapes: Vec<ParamShape> = out.params.iter().map(ParamShape::from_value).collect();
    let lowered = PgDialect.lower_to_sql(&out.graph, &shapes).unwrap();

    // Every binding index must be in bounds, matching build_spi_args in rpcql-pg-ext.
    for binding in &lowered.param_bindings {
        match *binding {
            ParamBinding::Whole(idx) => assert!(idx < out.params.len()),
            ParamBinding::ListElem { param, index } => {
                assert!(param < out.params.len());
                match &out.params[param] {
                    ParamValue::List(items) => assert!(index < items.len()),
                    other => panic!("expected list param, got {other:?}"),
                }
            }
        }
    }

    // All non-primitive scalars and Maybe<T> Unknowns passed as TEXTOID by scalar_to_spi_arg must
    // carry explicit CAST($k AS <TYPE>), and all-NULL/typed InParam lists must cast to <TYPE>[].
    for expected_cast in [
        "AS BOOLEAN)",
        "AS BIGINT)",
        "AS DOUBLE PRECISION)",
        "AS NUMERIC)",
        "AS BYTEA)",
        "AS UUID)",
        "AS TIMESTAMP)",
        "AS TIMESTAMPTZ)",
        "AS DATE)",
        "AS TIME)",
        "AS INTERVAL)",
        "AS JSONB)",
        "AS INET)",
        "AS UUID[])",
        "AS NUMERIC[])",
    ] {
        assert!(
            lowered.sql.contains(expected_cast),
            "missing `{expected_cast}` in lowered SQL:\n{}",
            lowered.sql
        );
    }

    // Confirm rpcql-pg-ext sends Unknown and all-NULL lists as String/TEXTOID and passes
    // non-primitive scalars as String/TEXTOID.
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");
    assert!(ext_src.contains("DatumWithOid::null::<String>()"));
    assert!(ext_src.contains("let nulls: Vec<Option<String>> = vec![None; items.len()];"));
}

#[test]
fn versioned_and_custom_schema_wrappers_still_target_rpcql_extension_schema() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::t;
query list() { t.map(\r -> { id: r.id }) }
query single() { t.map(\r -> { id: r.id }).first() }
query locked() { t.map(\r -> { id: r.id }).lock_for_update() }
query locked_one() { t.map(\r -> { id: r.id }).one().lock_for_share() }
modify del() { t.filter(\_ -> true).delete() }
modify del_ret() { t.filter(\_ -> true).delete().returning(\r -> { id: r.id }) }
"#;
    let module = compile_pg(ddl, src);
    let hash = module.content_hash().unwrap();
    let versioned = emit_sql_wrappers_versioned("app", &module).unwrap();
    let ver_schema = format!("rpcql_{}", &hash[..12]);

    assert!(versioned.contains("CREATE SCHEMA IF NOT EXISTS rpcql;"));
    assert!(versioned.contains(&format!("CREATE SCHEMA IF NOT EXISTS \"{ver_schema}\";")));
    assert!(versioned.contains("INSERT INTO rpcql.modules"));
    for entrypoint in [
        "rpcql._exec(",
        "rpcql._exec_value(",
        "rpcql._exec_volatile(",
        "rpcql._exec_value_volatile(",
        "rpcql._exec_mod_count(",
        "rpcql._exec_mod(",
    ] {
        assert!(
            versioned.contains(entrypoint),
            "versioned wrapper must delegate to `{entrypoint}`"
        );
    }
    assert!(versioned.contains(&format!("CREATE OR REPLACE FUNCTION \"{ver_schema}\".\"list\"")));

    let custom = emit_sql_wrappers_with_schema("app", "my\"schema", &module).unwrap();
    assert!(custom.contains("CREATE SCHEMA IF NOT EXISTS \"my\"\"schema\";"));
    assert!(custom.contains("INSERT INTO rpcql.modules"));
    assert!(custom.contains("rpcql._exec("));
}

#[test]
fn pg_ext_scalar_to_json_and_template_match_pg_runtime_decode_wire_contract() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    // Verify all 16 PgScalar variants appear in scalar_to_spi_arg and pg_scalar_to_json.
    for variant in [
        "PgScalar::Bool",
        "PgScalar::Int",
        "PgScalar::Float8",
        "PgScalar::Numeric",
        "PgScalar::Text",
        "PgScalar::Bytea",
        "PgScalar::Uuid",
        "PgScalar::Timestamp",
        "PgScalar::Timestamptz",
        "PgScalar::Date",
        "PgScalar::Time",
        "PgScalar::Interval",
        "PgScalar::Json",
        "PgScalar::Jsonb",
        "PgScalar::Inet",
        "PgScalar::Opaque",
    ] {
        let count = ext_src.matches(variant).count();
        assert!(
            count >= 2,
            "expected {variant} handled in both pg_scalar_to_json and scalar_to_spi_arg (found {count})"
        );
    }

    // Check enum rendering parity: unit -> string, 1-tuple -> unwrapped, N-tuple -> array, struct -> object.
    let render_start = ext_src.find("fn render_pg_template(").unwrap();
    let render_end = ext_src[render_start..].find("\nfn ").unwrap() + render_start;
    let render_body = &ext_src[render_start..render_end];
    assert!(render_body.contains("EnumTemplatePayload::Unit => Ok(serde_json::Value::String("));
    assert!(render_body.contains("if items.len() == 1"));
    assert!(render_body.contains("EnumTemplatePayload::Struct(fields)"));

    // Confirm decode_value accepts the exact hex format emitted by pg_scalar_to_json for Bytea.
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "import schema::t;\nquery q(b: bytea) { t.map(\\r -> { id: r.id }) }\n";
    let module = compile_pg(ddl, src);
    let bytes: Vec<u8> = vec![0x00, 0x0f, 0xde, 0xad, 0xbe, 0xef, 0xff];
    let mut hex = String::from("\\x");
    for b in &bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    let decoded = decode_value(&module, &Type::scalar("bytea"), &json!(hex)).unwrap();
    assert_eq!(decoded, Value::Scalar(PgScalar::Bytea(bytes)));

    // Confirm eval_query_value produces the ResultTemplate variants handled by render_pg_template.
    let src_tpl = r#"
import schema::t;
enum E { U, Single(int), Pair(int, text), Named { x: bool } }
struct S { e: E, items: List<int>, pair: (int, text) }
query composite() { S { e: E::Pair(1, "a"), items: [10, 20], pair: (2, "b") } }
"#;
    let m_tpl = compile_pg(ddl, src_tpl);
    let out = Interpreter::new(&m_tpl, &PgRuntime)
        .eval_query_value("composite", vec![])
        .unwrap();
    assert!(out.queries.is_empty());
    match out.template {
        ResultTemplate::Struct { fields, .. } => {
            assert_eq!(fields.len(), 3);
            assert!(matches!(
                &fields[0].1,
                ResultTemplate::Enum {
                    payload: EnumTemplatePayload::Tuple(ts),
                    ..
                } if ts.len() == 2
            ));
        }
        other => panic!("expected Struct template, got {other:?}"),
    }
}

#[test]
fn wrapper_param_sql_types_for_containers_and_maybe_align_with_to_jsonb() {
    assert_eq!(pg_sql_type(&Type::list(Type::int())), "BIGINT[]");
    assert_eq!(pg_sql_type(&Type::maybe(Type::list(Type::int()))), "BIGINT[]");
    assert_eq!(pg_sql_type(&Type::list(Type::maybe(Type::scalar("uuid")))), "UUID[]");
    assert_eq!(pg_sql_type(&Type::list(Type::list(Type::int()))), "JSONB");
    assert_eq!(pg_sql_type(&Type::Tuple(vec![Type::int(), Type::bool()])), "JSONB");
    assert_eq!(pg_sql_type(&Type::scalar("text[]")), "TEXT[]");

    // Verify decode_query_args_json accepts to_jsonb output shapes produced by wrappers.
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::t;
query q(a: Maybe<List<int>>, b: List<Maybe<int>>, c: List<List<int>>, d: (int, bool)) {
    t.map(\r -> { id: r.id })
}
"#;
    let module = compile_pg(ddl, src);
    let q = &module.queries[0];
    let decoded = decode_query_args_json(
        &module,
        q,
        &json!([null, [1, null, 2], [[3, 4], []], [7, true]]),
    )
    .unwrap();
    assert_eq!(decoded.len(), 4);
    assert_eq!(decoded[0], Value::Unknown);
}

#[test]
fn composite_query_containing_row_lock_routes_to_volatile_exec_value() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
import schema::t;
struct Wrap { rows: rel { id: int }, one_row: First<{ id: int }> }
query direct_locked_composite() {
    Wrap {
        rows: t.map(\r -> { id: r.id }).lock_for_update(),
        one_row: t.map(\r -> { id: r.id }).first(),
    }
}
query conditional_lock(lock: bool) {
    if lock {
        t.map(\r -> { id: r.id }).lock_for_share()
    } else {
        t.map(\r -> { id: r.id })
    }
}
"#;
    let module = compile_pg(ddl, src);
    assert!(module.queries[0].uses_row_locking);
    assert!(module.queries[1].uses_row_locking);

    let sql = emit_sql_wrappers("app", &module).unwrap();
    assert!(sql.contains("rpcql._exec_value_volatile("), "{sql}");
    assert!(sql.contains("rpcql._exec_volatile("), "{sql}");
    assert!(!sql.contains("rpcql._exec_value("), "{sql}");
    assert!(!sql.contains("rpcql._exec("), "{sql}");
}

#[test]
fn pg_ext_lower_mod_uses_full_module_schema_for_enum_casts() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");
    let fn_start = ext_src.find("fn lower_mod_call(").unwrap();
    let fn_end = ext_src[fn_start..].find("\nfn ").unwrap() + fn_start;
    let body = &ext_src[fn_start..fn_end];
    assert!(body.contains("rpcql_pg::sql::lower_mod_with_catalog("));
    assert!(body.contains("Some(&module.schema)"));
}

#[test]
fn pg_ext_exec_uses_spi_connect_mut_for_volatile_and_spi_connect_for_stable() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");
    for fn_name in ["fn exec_inner(", "fn exec_value_inner("] {
        let start = ext_src.find(fn_name).unwrap();
        let end = ext_src[start..].find("\nfn ").unwrap() + start;
        let body = &ext_src[start..end];
        assert!(body.contains("if volatile {"));
        assert!(body.contains("pgrx::Spi::connect_mut("));
        assert!(body.contains("pgrx::Spi::connect("));
        assert!(body.contains(".update("));
        assert!(body.contains(".select("));
    }
    for fn_name in ["fn exec_mod_rows_inner(", "fn exec_mod_count_inner("] {
        let start = ext_src.find(fn_name).unwrap();
        let end = ext_src[start..].find("\nfn ").unwrap() + start;
        let body = &ext_src[start..end];
        assert!(body.contains("pgrx::Spi::connect_mut("));
    }
}

#[test]
fn bug_pg_ext_pg_test_exec_inner_calls_match_arity() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");
    let def_idx = ext_src
        .find("\nfn exec_inner(")
        .expect("missing fn exec_inner definition")
        + 1;
    let def_params = slice_balanced_parens(&ext_src, def_idx + "fn exec_inner".len());
    let expected_arity = count_top_level_items(def_params);
    assert_eq!(expected_arity, 5);

    let mut mismatches = Vec::new();
    let needle = "crate::exec_inner(";
    let mut search_from = 0usize;
    while let Some(rel) = ext_src[search_from..].find(needle) {
        let call_idx = search_from + rel;
        let line = ext_src[..call_idx].bytes().filter(|&b| b == b'\n').count() + 1;
        let args = slice_balanced_parens(&ext_src, call_idx + needle.len() - 1);
        let got_arity = count_top_level_items(args);
        if got_arity != expected_arity {
            mismatches.push(format!("line {line}: got {got_arity} args, expected {expected_arity}"));
        }
        search_from = call_idx + needle.len();
    }
    assert!(
        mismatches.is_empty(),
        "crate::exec_inner call arity mismatches in rpcql-pg-ext/src/lib.rs: {mismatches:?}"
    );
}

#[test]
fn bug_emit_sql_wrappers_rejects_non_postgres_dialect_and_bad_format_version() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "import schema::t;\nquery q() { t.map(\\r -> { id: r.id }) }\n";
    let base = compile_pg(ddl, src);

    let mut wrong_dialect = base.clone();
    wrong_dialect.dialect = "mysql".to_string();
    assert!(
        emit_sql_wrappers("app", &wrong_dialect).is_err(),
        "emit_sql_wrappers should reject dialect `mysql` because rpcql-pg-ext rejects it at runtime"
    );

    let mut wrong_version = base;
    wrong_version.format_version = FORMAT_VERSION + 1;
    assert!(
        emit_sql_wrappers("app", &wrong_version).is_err(),
        "emit_sql_wrappers should reject mismatched format_version because rpcql-pg-ext rejects it at runtime"
    );
}

#[test]
fn bug_emit_sql_wrappers_rejects_reserved_pg_ext_names_in_rpcql_schema() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    for reserved in [
        "_exec",
        "_exec_value",
        "_exec_volatile",
        "_exec_value_volatile",
        "_exec_mod",
        "_exec_mod_count",
        "check_schema",
    ] {
        let src = format!(
            "import schema::t;\nquery {reserved}(a: text, b: text, c: text, d: jsonb) {{ t.map(\\r -> {{ id: r.id }}) }}\n"
        );
        let module = compile_pg(ddl, &src);
        assert!(
            emit_sql_wrappers("app", &module).is_err(),
            "emit_sql_wrappers in schema `rpcql` should reject reserved extension name `{reserved}`"
        );
    }
}

#[test]
fn bug_codegen_maybe_jsonb_column_preserves_sql_null() {
    let ddl = "CREATE TABLE docs (id BIGSERIAL PRIMARY KEY, meta JSONB);";
    let src = r#"
import schema::docs;
query get_docs() { docs.map(\d -> { id: d.id, meta: d.meta }) }
modify ins_doc(meta: Maybe<jsonb>) { docs.insert({ meta: meta }).returning(\d -> { meta: d.meta }) }
"#;
    let module = compile_pg(ddl, src);
    let sql = emit_sql_wrappers("app", &module).unwrap();
    // In PostgreSQL, (row_to_json(ROW(NULL::jsonb))::jsonb -> 'meta') is 'null'::jsonb (IS NULL is FALSE).
    assert!(
        !sql.contains("(_row->'meta') AS \"meta\""),
        "bare `(_row->'meta')` turns SQL NULL into JSONB 'null'; expected NULLIF/CASE or null-preserving extraction:\n{sql}"
    );
}

#[test]
fn bug_decode_value_accepts_json_null_for_json_and_jsonb() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = "import schema::t;\nquery q(a: json, b: jsonb) { t.map(\\r -> { id: r.id }) }\n";
    let module = compile_pg(ddl, src);
    assert_eq!(
        decode_value(&module, &Type::scalar("json"), &json!(null)).ok(),
        Some(Value::Scalar(PgScalar::Json("null".to_string())))
    );
    assert_eq!(
        decode_value(&module, &Type::scalar("jsonb"), &json!(null)).ok(),
        Some(Value::Scalar(PgScalar::Jsonb("null".to_string())))
    );
}

#[test]
fn row_lock_rejected_in_helper_fn_preserving_volatile_wrapper_soundness() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::t;
fn lock_rows() { t.map(\r -> { id: r.id }).lock_for_update() }
query q() { lock_rows() }
"#;
    let errs = compile(src, &cat, &PgDialect).unwrap_err();
    let combined = errs
        .iter()
        .map(|e| e.format(src))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined.contains("only be used directly inside a `query`"),
        "expected helper fn lock rejection so uses_row_locking stays sound, got:\n{combined}"
    );
}

#[test]
fn pg_ext_exec_mod_rows_enforces_returning_cardinality_without_limit() {
    let ext_src = read_repo_file("rpcql-pg-ext/src/lib.rs");

    let lower_start = ext_src
        .find("fn lower_mod_call(")
        .expect("missing fn lower_mod_call");
    let lower_end = ext_src[lower_start..].find("\nfn ").unwrap() + lower_start;
    let lower_body = &ext_src[lower_start..lower_end];
    assert!(
        lower_body.contains("RowCardinality") && lower_body.contains(".mod_return_row()"),
        "lower_mod_call should derive and return RowCardinality from return_type:\n{lower_body}"
    );

    let exec_start = ext_src
        .find("fn exec_mod_rows_inner(")
        .expect("missing fn exec_mod_rows_inner");
    let exec_end = ext_src[exec_start..].find("\nfn ").unwrap() + exec_start;
    let body = &ext_src[exec_start..exec_end];

    // Noop (`None` lowered SQL) must error on RowCardinality::One and return empty Vec otherwise.
    assert!(
        body.contains("if cardinality == RowCardinality::One"),
        "exec_mod_rows_inner must reject None lowering for RowCardinality::One:\n{body}"
    );
    assert!(
        body.contains("expected exactly 1 row, got 0"),
        "exec_mod_rows_inner must report expected 1 row on None:\n{body}"
    );

    // Must wrap RETURNING SQL without injecting LIMIT and pass None as the SPI row limit.
    assert!(
        !body.contains("LIMIT"),
        "exec_mod_rows_inner must not inject LIMIT into RETURNING SQL:\n{body}"
    );
    assert!(
        body.contains(".update(&wrapped_sql, None, &spi_args)"),
        "exec_mod_rows_inner must pass None as SPI limit so DML runs to completion:\n{body}"
    );

    // Must handle Many, Optional (truncate(1)), and One (out.len() != 1).
    assert!(
        body.contains("RowCardinality::Many => Ok(out)"),
        "exec_mod_rows_inner missing RowCardinality::Many arm:\n{body}"
    );
    assert!(
        body.contains("RowCardinality::Optional") && body.contains("out.truncate(1)"),
        "exec_mod_rows_inner must truncate to 1 row for RowCardinality::Optional:\n{body}"
    );
    assert!(
        body.contains("RowCardinality::One")
            && body.contains("out.len() != 1")
            && body.contains("expected exactly 1 row, got"),
        "exec_mod_rows_inner must reject out.len() != 1 for RowCardinality::One:\n{body}"
    );
}

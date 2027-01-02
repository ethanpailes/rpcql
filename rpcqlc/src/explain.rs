use crate::{format_diagnostics, load_catalog_from_paths, mysql_test, pg_test, registry};
use clap::Args;
use mysql::prelude::*;
use rpcql_core::{
    CompiledModule, Dialect, ExplainRequest, ModPlanKind, ParamBinding, ParamShape, ParamValue,
    RowCardinality, SqlQuery, Type,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_mysql::{MariadbDialect, MysqlDialect, MysqlRuntime, MysqlScalar};
use rpcql_pg::{PgDialect, PgRuntime, PgScalar};
use rpcql_sqlite::{SqliteDialect, SqliteRuntime, SqliteScalar};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

#[derive(Args)]
pub(crate) struct ExplainArgs {
    /// Path to the entry `.rpcql` source file.
    pub source: PathBuf,

    /// Qualified `query` or `modify` entry point name (e.g. `inventory::get_vehicle`).
    pub entry: String,

    /// Target database dialect (built-in: `sqlite`, `postgres`, `mysql`, `mariadb`, or any custom name with `--backend`).
    #[arg(long, default_value = "sqlite")]
    pub dialect: String,

    /// Path to an external backend executable speaking the rpcql JSONL protocol.
    #[arg(long)]
    pub backend: Option<PathBuf>,

    /// Path to one or more SQL DDL setup files (e.g. `CREATE TABLE ...`).
    #[arg(long = "ddl", conflicts_with = "schema_json")]
    pub ddl: Vec<PathBuf>,

    /// Path to a canonical `schema.json` catalog file.
    #[arg(long = "schema-json", conflicts_with = "ddl")]
    pub schema_json: Option<PathBuf>,

    /// Entry point arguments as a JSON array (positional) or JSON object (keyed by parameter name).
    #[arg(long, conflicts_with = "args_file")]
    pub args: Option<String>,

    /// Read entry point arguments JSON from a file.
    #[arg(long = "args-file", conflicts_with = "args")]
    pub args_file: Option<PathBuf>,

    /// Print only the lowered SQL and bound parameters without running EXPLAIN against a database.
    #[arg(long = "sql-only")]
    pub sql_only: bool,

    /// Database connection URL (also reads `RPCQL_DB_URL`, then `DATABASE_URL`).
    /// For SQLite, defaults to an in-memory database initialized from `--ddl`.
    #[arg(long = "db-url")]
    pub db_url: Option<String>,
}

enum EntryRef<'a> {
    Query(&'a rpcql_core::ScriptQuery),
    Modify(&'a rpcql_core::ScriptMod),
}

struct LoweredStmt<S> {
    label: String,
    sql_query: SqlQuery,
    params: Vec<ParamValue<S>>,
    formatted_params: Vec<String>,
}

enum ExplainPlan<S> {
    NoSql { header: String, reason: &'static str },
    Statements(Vec<LoweredStmt<S>>),
}

pub(crate) fn run_explain(args: ExplainArgs) -> Result<(), String> {
    let backend = registry::builtin_registry().resolve(&args.dialect, args.backend.as_deref())?;
    let source = fs::read_to_string(&args.source)
        .map_err(|e| format!("failed to read `{}`: {e}", args.source.display()))?;
    let root_dir = args
        .source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let loader = rpcql_compiler::FsModuleLoader::new(root_dir);

    let catalog = load_catalog_from_paths(&args.ddl, args.schema_json.as_deref(), backend.dialect())?;
    let output = rpcql_compiler::compile_with_loader(&source, &loader, &catalog, backend.dialect())
        .map_err(|errs| format_diagnostics(&errs, &loader, &source))?;

    let raw_args_json = read_args_json(&args)?;
    let db_url = args
        .db_url
        .or_else(|| std::env::var("RPCQL_DB_URL").ok())
        .or_else(|| std::env::var("DATABASE_URL").ok());
    let ddl_sql = if !args.ddl.is_empty() {
        Some(read_ddl_files(&args.ddl)?)
    } else {
        None
    };

    let rendered = backend.explain(ExplainRequest {
        module: &output.module,
        entry: &args.entry,
        args: &raw_args_json,
        sql_only: args.sql_only,
        db_url: db_url.as_deref(),
        ddl_sql: ddl_sql.as_deref(),
    })?;
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
    Ok(())
}

pub(crate) fn explain_sqlite(req: ExplainRequest<'_>) -> Result<String, String> {
    let plan = lower_entry(
        req.module,
        req.entry,
        "sqlite",
        req.args,
        &SqliteDialect,
        &SqliteRuntime,
        |module, kind, name, named_params, json| {
            rpcql_sqlite::decode_args_json(module, kind, name, named_params, json)
        },
        format_sqlite_scalar,
    )?;
    let explain_lines = if req.sql_only {
        None
    } else if let ExplainPlan::Statements(ref stmts) = plan {
        let ddl_sql = if req.db_url.is_none() || req.db_url == Some(":memory:") {
            Some(req.ddl_sql.ok_or_else(|| {
                "running `EXPLAIN` on an in-memory SQLite database requires `--ddl <file>` (or pass `--db-url <path>` or `--sql-only`)"
                    .to_string()
            })?)
        } else {
            None
        };
        let pairs: Vec<(&SqlQuery, &[ParamValue<SqliteScalar>])> = stmts
            .iter()
            .map(|stmt| (&stmt.sql_query, stmt.params.as_slice()))
            .collect();
        let plans = rpcql_sqlite::explain_query_plans(req.db_url, ddl_sql, &pairs)
            .map_err(|e| format!("SQLite EXPLAIN failed: {e}"))?;
        Some(plans)
    } else {
        None
    };
    Ok(format_plan(&plan, '?', explain_lines.as_deref()))
}

pub(crate) fn explain_pg(req: ExplainRequest<'_>) -> Result<String, String> {
    let plan = lower_entry(
        req.module,
        req.entry,
        "postgres",
        req.args,
        &PgDialect,
        &PgRuntime,
        |module, kind, name, _named_params, json| match kind {
            "query" => {
                let query = module
                    .queries
                    .iter()
                    .find(|q| q.name == name)
                    .ok_or_else(|| format!("unknown query `{name}`"))?;
                rpcql_pg::decode_query_args_json(module, query, json)
            }
            _ => {
                let modify = module
                    .modifications
                    .iter()
                    .find(|m| m.name == name)
                    .ok_or_else(|| format!("unknown modify `{name}`"))?;
                rpcql_pg::decode_mod_args_json(module, modify, json)
            }
        },
        format_pg_scalar,
    )?;
    let explain_lines = if req.sql_only {
        None
    } else if let ExplainPlan::Statements(ref stmts) = plan {
        let url = req.db_url.ok_or_else(|| {
            "`--db-url <url>` (or `RPCQL_DB_URL` / `DATABASE_URL`) is required to run `EXPLAIN` against PostgreSQL (or pass `--sql-only`)"
                .to_string()
        })?;
        Some(run_pg_explain(url, stmts)?)
    } else {
        None
    };
    Ok(format_plan(&plan, '$', explain_lines.as_deref()))
}

pub(crate) fn explain_mysql(req: ExplainRequest<'_>, mariadb: bool) -> Result<String, String> {
    let (dialect_name, dialect): (&str, &dyn Dialect) = if mariadb {
        ("mariadb", &MariadbDialect)
    } else {
        ("mysql", &MysqlDialect)
    };
    let plan = lower_entry(
        req.module,
        req.entry,
        dialect_name,
        req.args,
        dialect,
        &MysqlRuntime,
        |module, kind, name, named_params, json| {
            rpcql_mysql::runtime::decode_args_json(module, kind, name, named_params, json)
        },
        format_mysql_scalar,
    )?;
    let explain_lines = if req.sql_only {
        None
    } else if let ExplainPlan::Statements(ref stmts) = plan {
        let url = req.db_url.ok_or_else(|| {
            "`--db-url <url>` (or `RPCQL_DB_URL` / `DATABASE_URL`) is required to run `EXPLAIN` against MySQL/MariaDB (or pass `--sql-only`)"
                .to_string()
        })?;
        Some(run_mysql_explain(url, stmts)?)
    } else {
        None
    };
    Ok(format_plan(&plan, '?', explain_lines.as_deref()))
}

fn read_args_json(args: &ExplainArgs) -> Result<serde_json::Value, String> {
    let text = if let Some(inline) = &args.args {
        inline.clone()
    } else if let Some(path) = &args.args_file {
        fs::read_to_string(path)
            .map_err(|e| format!("failed to read args file `{}`: {e}", path.display()))?
    } else {
        return Ok(serde_json::Value::Array(Vec::new()));
    };
    serde_json::from_str(&text).map_err(|e| format!("failed to parse `--args` as JSON: {e}"))
}

fn read_ddl_files(paths: &[PathBuf]) -> Result<String, String> {
    let mut ddl_sql = String::new();
    for path in paths {
        let chunk = fs::read_to_string(path)
            .map_err(|e| format!("failed to read DDL `{}`: {e}", path.display()))?;
        ddl_sql.push_str(&chunk);
        ddl_sql.push('\n');
    }
    Ok(ddl_sql)
}

fn normalize_args_json(
    kind: &str,
    name: &str,
    named_params: &[(String, Type)],
    raw: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    match raw {
        serde_json::Value::Array(_) => Ok(raw.clone()),
        serde_json::Value::Object(map) => {
            let expected: BTreeSet<&str> = named_params.iter().map(|(k, _)| k.as_str()).collect();
            for key in map.keys() {
                if !expected.contains(key.as_str()) {
                    return Err(format!(
                        "unknown argument `{key}` for {kind} `{name}`"
                    ));
                }
            }
            let mut positional = Vec::with_capacity(named_params.len());
            for (param_name, _) in named_params {
                match map.get(param_name) {
                    Some(val) => positional.push(val.clone()),
                    None => {
                        return Err(format!(
                            "missing required argument `{param_name}` for {kind} `{name}`"
                        ));
                    }
                }
            }
            Ok(serde_json::Value::Array(positional))
        }
        _ => Err(
            "expected `--args` to be a JSON array (positional) or JSON object (keyed by parameter name)"
                .to_string(),
        ),
    }
}

fn lookup_entry<'a>(module: &'a CompiledModule, name: &str) -> Result<EntryRef<'a>, String> {
    if let Some(query) = module.queries.iter().find(|q| q.name == name) {
        return Ok(EntryRef::Query(query));
    }
    if let Some(modify) = module.modifications.iter().find(|m| m.name == name) {
        return Ok(EntryRef::Modify(modify));
    }
    let mut available: Vec<String> = module
        .queries
        .iter()
        .map(|q| format!("{} (query)", q.name))
        .chain(module.modifications.iter().map(|m| format!("{} (modify)", m.name)))
        .collect();
    available.sort();
    if available.is_empty() {
        Err(format!("unknown entry point `{name}` (module defines no entry points)"))
    } else {
        Err(format!(
            "unknown entry point `{name}`; available entry points:\n  {}",
            available.join("\n  ")
        ))
    }
}

fn cardinality_label(cardinality: RowCardinality) -> &'static str {
    match cardinality {
        RowCardinality::Many => "many",
        RowCardinality::Optional => "optional",
        RowCardinality::One => "one",
    }
}

fn format_bound_params<S>(
    eval_params: &[ParamValue<S>],
    bindings: &[ParamBinding],
    fmt_scalar: fn(&S) -> String,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let rendered = match binding {
            ParamBinding::Whole(idx) => match &eval_params[*idx] {
                ParamValue::Scalar(scalar) => fmt_scalar(scalar),
                ParamValue::Unknown => "NULL".to_string(),
                ParamValue::List(items) => {
                    let parts: Vec<String> = items
                        .iter()
                        .map(|item| item.as_ref().map_or_else(|| "NULL".to_string(), fmt_scalar))
                        .collect();
                    format!("[{}]", parts.join(", "))
                }
            },
            ParamBinding::ListElem { param, index } => match &eval_params[*param] {
                ParamValue::List(items) => items[*index]
                    .as_ref()
                    .map_or_else(|| "NULL".to_string(), fmt_scalar),
                _ => return Err("expected list param for ListElem binding".to_string()),
            },
        };
        out.push(rendered);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn lower_entry<D, R, Decode>(
    module: &CompiledModule,
    entry_name: &str,
    dialect_name: &str,
    raw_args_json: &serde_json::Value,
    dialect: &D,
    runtime: &R,
    decode_args: Decode,
    fmt_scalar: fn(&R::Scalar) -> String,
) -> Result<ExplainPlan<R::Scalar>, String>
where
    D: Dialect + ?Sized,
    R: rpcql_core::HostRuntime,
    R::Scalar: Clone,
    Decode: FnOnce(
        &CompiledModule,
        &str,
        &str,
        &[(String, Type)],
        &serde_json::Value,
    ) -> Result<Vec<Value<R::Scalar>>, String>,
{
    let interp = Interpreter::new(module, runtime);
    match lookup_entry(module, entry_name)? {
        EntryRef::Query(query) => {
            let positional = normalize_args_json("query", &query.name, &query.named_params, raw_args_json)?;
            let decoded = decode_args(module, "query", &query.name, &query.named_params, &positional)?;
            let eval_out = interp
                .eval_query_value(&query.name, decoded)
                .map_err(|e| format!("failed to evaluate query `{}`: {e}", query.name))?;
            if eval_out.queries.is_empty() {
                return Ok(ExplainPlan::NoSql {
                    header: format!("-- query {} ({dialect_name})", query.name),
                    reason: "no SQL statements (evaluated purely in script phase)",
                });
            }
            let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
            let total = eval_out.queries.len();
            let mut stmts = Vec::with_capacity(total);
            for (i, slot) in eval_out.queries.iter().enumerate() {
                let sql_query = dialect
                    .lower_to_sql(&slot.graph, &shapes)
                    .map_err(|e| format!("failed to lower query `{}`: {e}", query.name))?;
                let formatted_params =
                    format_bound_params(&eval_out.params, &sql_query.param_bindings, fmt_scalar)?;
                let card = cardinality_label(slot.cardinality);
                let label = if total == 1 {
                    format!("-- query {} ({dialect_name}, {card})", query.name)
                } else {
                    format!(
                        "-- query {} [slot {}/{total}, {card}] ({dialect_name})",
                        query.name,
                        i + 1
                    )
                };
                stmts.push(LoweredStmt {
                    label,
                    sql_query,
                    params: eval_out.params.clone(),
                    formatted_params,
                });
            }
            Ok(ExplainPlan::Statements(stmts))
        }
        EntryRef::Modify(modify) => {
            let positional = normalize_args_json("modify", &modify.name, &modify.named_params, raw_args_json)?;
            let decoded = decode_args(module, "modify", &modify.name, &modify.named_params, &positional)?;
            let eval_out = interp
                .eval_modify(&modify.name, decoded)
                .map_err(|e| format!("failed to evaluate modify `{}`: {e}", modify.name))?;
            let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
            let lowered = if dialect_name == "postgres" {
                rpcql_pg::sql::lower_mod_with_catalog(&eval_out.plan, &shapes, Some(&module.schema))
            } else {
                dialect.lower_mod_to_sql(&eval_out.plan, &shapes)
            }
            .map_err(|e| format!("failed to lower modify `{}`: {e}", modify.name))?;
            let header = match eval_out.return_type.mod_return_row() {
                Some((card @ (RowCardinality::Optional | RowCardinality::One), _)) => {
                    format!(
                        "-- modify {} ({dialect_name}, {})",
                        modify.name,
                        cardinality_label(card)
                    )
                }
                _ => format!("-- modify {} ({dialect_name})", modify.name),
            };
            let Some(sql_query) = lowered else {
                let reason = match &eval_out.plan.kind {
                    ModPlanKind::Noop => "no-op (mod::noop)",
                    ModPlanKind::InsertMany { rows, .. } if rows.is_empty() => {
                        "no-op (no rows to insert)"
                    }
                    _ => "no-op (no columns assigned)",
                };
                return Ok(ExplainPlan::NoSql { header, reason });
            };
            let formatted_params =
                format_bound_params(&eval_out.params, &sql_query.param_bindings, fmt_scalar)?;
            Ok(ExplainPlan::Statements(vec![LoweredStmt {
                label: header,
                sql_query,
                params: eval_out.params,
                formatted_params,
            }]))
        }
    }
}

fn run_pg_explain(db_url: &str, stmts: &[LoweredStmt<PgScalar>]) -> Result<Vec<Vec<String>>, String> {
    let mut client = postgres::Client::connect(db_url, postgres::NoTls)
        .map_err(|e| format!("failed to connect to PostgreSQL: {e}"))?;
    let mut tx = client
        .transaction()
        .map_err(|e| format!("failed to begin PostgreSQL transaction: {e}"))?;
    let mut all_plans = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        let pg_params = pg_test::bind_pg_params(&stmt.params, &stmt.sql_query.param_bindings)?;
        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            pg_params.iter().map(|p| p.as_to_sql()).collect();
        let explain_sql = format!("EXPLAIN {}", stmt.sql_query.sql);
        let rows = tx
            .query(&explain_sql, &param_refs)
            .map_err(|e| format!("PostgreSQL EXPLAIN failed: {e}"))?;
        let lines: Vec<String> = rows.into_iter().map(|row| row.get::<_, String>(0)).collect();
        all_plans.push(lines);
    }
    let _ = tx.rollback();
    Ok(all_plans)
}

fn run_mysql_explain(
    db_url: &str,
    stmts: &[LoweredStmt<MysqlScalar>],
) -> Result<Vec<Vec<String>>, String> {
    let opts = mysql::Opts::from_url(db_url)
        .map_err(|e| format!("invalid MySQL/MariaDB URL `{db_url}`: {e}"))?;
    let mut conn =
        mysql::Conn::new(opts).map_err(|e| format!("failed to connect to MySQL/MariaDB: {e}"))?;
    let mut all_plans = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        let bound = mysql_test::bind_mysql_params(&stmt.params, &stmt.sql_query.param_bindings)?;
        let explain_sql = format!("EXPLAIN {}", stmt.sql_query.sql);
        let result = conn
            .exec_iter(&explain_sql, bound)
            .map_err(|e| format!("MySQL EXPLAIN failed: {e}"))?;
        let mut headers: Vec<String> = Vec::new();
        let mut table_rows: Vec<Vec<String>> = Vec::new();
        for row_res in result {
            let row = row_res.map_err(|e| format!("failed to read MySQL EXPLAIN row: {e}"))?;
            if headers.is_empty() {
                headers = row
                    .columns_ref()
                    .iter()
                    .map(|col| col.name_str().into_owned())
                    .collect();
            }
            let cells: Vec<String> = (0..headers.len())
                .map(|i| row.as_ref(i).map_or_else(|| "NULL".to_string(), format_mysql_wire_value))
                .collect();
            table_rows.push(cells);
        }
        all_plans.push(format_table(&headers, &table_rows));
    }
    Ok(all_plans)
}

fn format_mysql_wire_value(val: &mysql::Value) -> String {
    match val {
        mysql::Value::NULL => "NULL".to_string(),
        mysql::Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        mysql::Value::Int(i) => i.to_string(),
        mysql::Value::UInt(u) => u.to_string(),
        mysql::Value::Float(f) => f.to_string(),
        mysql::Value::Double(d) => d.to_string(),
        mysql::Value::Date(y, m, d, h, min, s, us) => {
            if *us == 0 {
                format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}")
            } else {
                format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}.{us:06}")
            }
        }
        mysql::Value::Time(neg, days, h, m, s, us) => {
            let sign = if *neg { "-" } else { "" };
            let total_h = (*days as u64) * 24 + (*h as u64);
            format!("{sign}{total_h:02}:{m:02}:{s:02}.{us:06}")
        }
    }
}

fn format_table(headers: &[String], rows: &[Vec<String>]) -> Vec<String> {
    if headers.is_empty() {
        return Vec::new();
    }
    let mut widths: Vec<usize> = headers.iter().map(String::len).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if cell.len() > widths[i] {
                widths[i] = cell.len();
            }
        }
    }
    let render_row = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, cell)| format!("{cell:<width$}", width = widths[i]))
            .collect::<Vec<_>>()
            .join(" | ")
            .trim_end()
            .to_string()
    };
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(render_row(headers));
    lines.push(
        widths
            .iter()
            .map(|&w| "-".repeat(w))
            .collect::<Vec<_>>()
            .join("-+-"),
    );
    for row in rows {
        lines.push(render_row(row));
    }
    lines
}

fn format_plan<S>(
    plan: &ExplainPlan<S>,
    placeholder: char,
    explain_lines: Option<&[Vec<String>]>,
) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    match plan {
        ExplainPlan::NoSql { header, reason } => {
            let _ = writeln!(out, "{header}: {reason}");
        }
        ExplainPlan::Statements(stmts) => {
            for (i, stmt) in stmts.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                let _ = writeln!(out, "{}", stmt.label);
                let _ = writeln!(out, "{}", stmt.sql_query.sql);
                if stmt.formatted_params.is_empty() {
                    out.push_str("-- params: (none)\n");
                } else {
                    out.push_str("-- params:\n");
                    for (param_idx, val) in stmt.formatted_params.iter().enumerate() {
                        let _ = writeln!(out, "--   {placeholder}{} = {val}", param_idx + 1);
                    }
                }
                if let Some(all_plans) = explain_lines {
                    out.push_str("-- explain:\n");
                    for line in &all_plans[i] {
                        let _ = writeln!(out, "{line}");
                    }
                }
            }
        }
    }
    out
}

fn format_bytes(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2 + 2);
    hex.push_str("0x");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn format_sqlite_scalar(scalar: &SqliteScalar) -> String {
    match scalar {
        SqliteScalar::Bool(b) => b.to_string(),
        SqliteScalar::Int(i) => i.to_string(),
        SqliteScalar::Real(r) => r.to_string(),
        SqliteScalar::Text(t) => format!("{t:?}"),
        SqliteScalar::Blob(b) => format_bytes(b),
    }
}

fn format_pg_scalar(scalar: &PgScalar) -> String {
    match scalar {
        PgScalar::Bool(b) => b.to_string(),
        PgScalar::Int(i) => i.to_string(),
        PgScalar::Float8(f) => f.to_string(),
        PgScalar::Numeric(t) => t.clone(),
        PgScalar::Text(t)
        | PgScalar::Uuid(t)
        | PgScalar::Timestamp(t)
        | PgScalar::Timestamptz(t)
        | PgScalar::Date(t)
        | PgScalar::Time(t)
        | PgScalar::Interval(t)
        | PgScalar::Json(t)
        | PgScalar::Jsonb(t)
        | PgScalar::Inet(t) => format!("{t:?}"),
        PgScalar::Bytea(b) => format_bytes(b),
        PgScalar::Opaque { ty, value } => format!("{value:?}::{ty}"),
    }
}

fn format_mysql_scalar(scalar: &MysqlScalar) -> String {
    match scalar {
        MysqlScalar::Bool(b) => b.to_string(),
        MysqlScalar::Int(i) => i.to_string(),
        MysqlScalar::Float8(f) => f.to_string(),
        MysqlScalar::Numeric(t) => t.clone(),
        MysqlScalar::Text(t)
        | MysqlScalar::Datetime(t)
        | MysqlScalar::Timestamp(t)
        | MysqlScalar::Date(t)
        | MysqlScalar::Time(t)
        | MysqlScalar::Json(t) => format!("{t:?}"),
        MysqlScalar::Blob(b) => format_bytes(b),
    }
}

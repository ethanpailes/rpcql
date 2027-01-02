use super::{
    PyDecoders, PyImports, decode_value_expr, emit_docstring, format_params_sig, format_py_type,
    py_ident, py_param_ident, row_class_name,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PyPgDriver {
    Psycopg,
    PsycopgAsync,
}

impl PyPgDriver {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "psycopg" => Ok(Self::Psycopg),
            "psycopg-async" => Ok(Self::PsycopgAsync),
            other => Err(format!(
                "unsupported Python PostgreSQL driver `{other}` (expected `psycopg` or `psycopg-async`)"
            )),
        }
    }

    fn is_async(self) -> bool {
        matches!(self, Self::PsycopgAsync)
    }
}

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
    decoders: &mut PyDecoders,
) -> Result<(), String> {
    let driver = PyPgDriver::parse(ctx.driver)?;
    imports.add_from("typing", "Any");
    imports.add_from("typing", "Protocol");

    let conn_proto = match driver {
        PyPgDriver::Psycopg => {
            out.push_str(concat!(
                "class _Cursor(Protocol):\n",
                "    def execute(self, query: Any, params: Any = None) -> Any: ...\n",
                "    def fetchall(self) -> list[tuple[Any, ...]]: ...\n",
                "    def fetchone(self) -> tuple[Any, ...] | None: ...\n",
                "    def __enter__(self) -> _Cursor: ...\n",
                "    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> Any: ...\n",
                "\n",
                "\n",
                "class Connection(Protocol):\n",
                "    \"\"\"Satisfied by ``psycopg.Connection`` and ``psycopg2.extensions.connection``.\"\"\"\n",
                "\n",
                "    def cursor(self) -> _Cursor: ...\n",
                "\n",
                "\n",
            ));
            "Connection"
        }
        PyPgDriver::PsycopgAsync => {
            out.push_str(concat!(
                "class _AsyncCursor(Protocol):\n",
                "    async def execute(self, query: Any, params: Any = None) -> Any: ...\n",
                "    async def fetchall(self) -> list[tuple[Any, ...]]: ...\n",
                "    async def fetchone(self) -> tuple[Any, ...] | None: ...\n",
                "    async def __aenter__(self) -> _AsyncCursor: ...\n",
                "    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> Any: ...\n",
                "\n",
                "\n",
                "class AsyncConnection(Protocol):\n",
                "    \"\"\"Satisfied by ``psycopg.AsyncConnection``.\"\"\"\n",
                "\n",
                "    def cursor(self) -> _AsyncCursor: ...\n",
                "\n",
                "\n",
            ));
            "AsyncConnection"
        }
    };

    let _ = writeln!(out, "class {client_name}:");
    let _ = writeln!(
        out,
        "    def __init__(self, conn: {conn_proto}) -> None:\n        self._conn = conn"
    );

    let schema_sql = escape_percent(&quote_pg_ident(ctx.pg_schema));

    for q in &ctx.interface.queries {
        let fn_name = q.pg_fn_name();
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                driver,
                &schema_sql,
                &q.name,
                &fn_name,
                q.doc.as_deref(),
                &q.params,
                rt,
                ctx,
                imports,
                needs_json_helper,
                decoders,
            )?;
            continue;
        }
        emit_rows_method(
            out,
            driver,
            &schema_sql,
            &q.name,
            &fn_name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
            RowCardinality::Many,
            ctx,
            imports,
            needs_json_helper,
        )?;
    }

    for m in &ctx.interface.modifications {
        let fn_name = m.pg_fn_name();
        match &m.returns {
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                emit_rows_method(
                    out,
                    driver,
                    &schema_sql,
                    &m.name,
                    &fn_name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    imports,
                    needs_json_helper,
                )?;
            }
            InterfaceModReturn::Count => {
                emit_count_method(
                    out,
                    driver,
                    &schema_sql,
                    &m.name,
                    &fn_name,
                    m.doc.as_deref(),
                    &m.params,
                    ctx,
                    imports,
                    needs_json_helper,
                )?;
            }
        }
    }

    out.push_str("\n\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_params(
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let sig = format_params_sig(params, ctx, imports)?;
    let mut placeholders = Vec::with_capacity(params.len());
    let mut bind_exprs = Vec::with_capacity(params.len());

    for p in params {
        let pname = py_param_ident(&p.name);
        if is_jsonb_param(&p.ty) {
            imports.add_alias("json", "_json");
            *needs_json_helper = true;
            placeholders.push("CAST(%s AS JSONB)".to_string());
            if p.ty.is_maybe() {
                bind_exprs.push(format!(
                    "_json.dumps(_to_rpcql_json({pname})) if {pname} is not None else None"
                ));
            } else {
                bind_exprs.push(format!("_json.dumps(_to_rpcql_json({pname}))"));
            }
        } else if let Some(pg_json) = json_scalar_pg_type(&p.ty) {
            imports.add_alias("json", "_json");
            placeholders.push(format!("CAST(%s AS {pg_json})"));
            if p.ty.is_maybe() {
                bind_exprs.push(format!(
                    "_json.dumps({pname}) if {pname} is not None else None"
                ));
            } else {
                bind_exprs.push(format!("_json.dumps({pname})"));
            }
        } else if let InterfaceType::List { inner } = p.ty.unwrap_maybe()
            && let Some(pg_json) = json_scalar_pg_type(inner)
        {
            imports.add_alias("json", "_json");
            placeholders.push(format!("CAST(%s AS {pg_json}[])"));
            let map_expr = if inner.is_maybe() {
                format!(
                    "[_json.dumps(_item) if _item is not None else None for _item in {pname}]"
                )
            } else {
                format!("[_json.dumps(_item) for _item in {pname}]")
            };
            if p.ty.is_maybe() {
                bind_exprs.push(format!("{map_expr} if {pname} is not None else None"));
            } else {
                bind_exprs.push(map_expr);
            }
        } else if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(CAST(%s AS {src_ty}) AS {pg_ty})"));
            bind_exprs.push(pname);
        } else {
            placeholders.push("%s".to_string());
            bind_exprs.push(pname);
        }
    }

    Ok((sig, placeholders, bind_exprs))
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    driver: PyPgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) =
        prepare_params(params, ctx, imports, needs_json_helper)?;
    let mut select_cols = Vec::with_capacity(fields.len());
    for (cname, cty) in fields {
        let qi = escape_percent(&quote_pg_ident(cname));
        if string_cast_pg_type(cty, ctx).is_some() {
            select_cols.push(format!("CAST({qi} AS TEXT) AS {qi}"));
        } else {
            select_cols.push(qi);
        }
    }
    let select_list = if select_cols.is_empty() {
        "1 AS \"__empty\"".to_string()
    } else {
        select_cols.join(", ")
    };
    let sql = format!(
        "SELECT {select_list} FROM {schema_sql}.{}({})",
        escape_percent(&quote_pg_ident(pg_fn_name)),
        placeholders.join(", ")
    );

    let method = py_ident(name);
    let row_name = row_class_name(name);
    let async_kw = if driver.is_async() { "async " } else { "" };
    let await_kw = if driver.is_async() { "await " } else { "" };
    let params_tuple = format_py_tuple(&bind_exprs);

    let ret_ty = match cardinality {
        RowCardinality::Many => format!("list[{row_name}]"),
        RowCardinality::Optional => format!("{row_name} | None"),
        RowCardinality::One => row_name.clone(),
    };
    let lead = match cardinality {
        RowCardinality::Many => "return",
        RowCardinality::Optional | RowCardinality::One => "_rpcql_out =",
    };

    out.push('\n');
    let _ = writeln!(out, "    {async_kw}def {method}({sig}) -> {ret_ty}:");
    emit_docstring(out, doc, "        ");
    let sql_lit = serde_json::to_string(&sql).expect("string serialization is infallible");
    let _ = writeln!(out, "        _rpcql_sql = {sql_lit}");
    let _ = writeln!(out, "        {async_kw}with self._conn.cursor() as _rpcql_cur:");
    let _ = writeln!(
        out,
        "            {await_kw}_rpcql_cur.execute(_rpcql_sql, {params_tuple})"
    );
    let _ = writeln!(out, "            _rpcql_rows = {await_kw}_rpcql_cur.fetchall()");
    if fields.is_empty() {
        let _ = writeln!(out, "        {lead} [{row_name}() for _ in _rpcql_rows]");
    } else {
        let _ = writeln!(out, "        {lead} [");
        let _ = writeln!(out, "            {row_name}(");
        for (i, (cname, cty)) in fields.iter().enumerate() {
            let fname = py_ident(cname);
            let expr = decode_pg_col(i, cty, ctx);
            let _ = writeln!(out, "                {fname}={expr},");
        }
        out.push_str("            )\n");
        out.push_str("            for _rpcql_row in _rpcql_rows\n");
        out.push_str("        ]\n");
    }
    match cardinality {
        RowCardinality::Many => {}
        RowCardinality::Optional => {
            out.push_str("        return _rpcql_out[0] if _rpcql_out else None\n");
        }
        RowCardinality::One => {
            let err_prefix = serde_json::to_string(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ))
            .expect("string serialization is infallible");
            out.push_str("        if len(_rpcql_out) != 1:\n");
            let _ = writeln!(
                out,
                "            raise ValueError({err_prefix} + str(len(_rpcql_out)))"
            );
            out.push_str("        return _rpcql_out[0]\n");
        }
    }
    Ok(())
}

enum PgStrFallback {
    None,
    Always,
    JsonContainerOrQuoted,
}

fn pg_str_fallback(ty: &InterfaceType) -> PgStrFallback {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => match name.as_str() {
            "bool" | "int" | "float8" => PgStrFallback::Always,
            _ => PgStrFallback::None,
        },
        InterfaceType::Enum { .. } => PgStrFallback::JsonContainerOrQuoted,
        _ => PgStrFallback::Always,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    driver: PyPgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
    decoders: &mut PyDecoders,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) =
        prepare_params(params, ctx, imports, needs_json_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        escape_percent(&quote_pg_ident(pg_fn_name)),
        placeholders.join(", ")
    );

    let method = py_ident(name);
    let ret_ty = format_py_type(return_type, ctx, imports)?;
    let async_kw = if driver.is_async() { "async " } else { "" };
    let await_kw = if driver.is_async() { "await " } else { "" };
    let params_tuple = format_py_tuple(&bind_exprs);

    out.push('\n');
    let _ = writeln!(out, "    {async_kw}def {method}({sig}) -> {ret_ty}:");
    emit_docstring(out, doc, "        ");
    let sql_lit = serde_json::to_string(&sql).expect("string serialization is infallible");
    let _ = writeln!(out, "        _rpcql_sql = {sql_lit}");
    let _ = writeln!(out, "        {async_kw}with self._conn.cursor() as _rpcql_cur:");
    let _ = writeln!(
        out,
        "            {await_kw}_rpcql_cur.execute(_rpcql_sql, {params_tuple})"
    );
    let _ = writeln!(out, "            _rpcql_row = {await_kw}_rpcql_cur.fetchone()");
    out.push_str("        if _rpcql_row is None:\n");
    let _ = writeln!(
        out,
        "            raise RuntimeError(\"rpcql query `{name}` returned no row\")"
    );
    out.push_str("        _rpcql_val = _rpcql_row[0]\n");
    match pg_str_fallback(return_type) {
        PgStrFallback::Always => {
            imports.add_alias("json", "_json");
            out.push_str("        if isinstance(_rpcql_val, str):\n");
            out.push_str("            _rpcql_val = _json.loads(_rpcql_val)\n");
        }
        PgStrFallback::JsonContainerOrQuoted => {
            imports.add_alias("json", "_json");
            out.push_str("        if isinstance(_rpcql_val, str) and (_rpcql_val == \"null\" or _rpcql_val.startswith((\"{\", \"\\\"\"))):\n");
            out.push_str("            _rpcql_val = _json.loads(_rpcql_val)\n");
        }
        PgStrFallback::None => {}
    }
    let decoded = decode_value_expr(return_type, "_rpcql_val", ctx, imports, decoders)?;
    let _ = writeln!(out, "        return {decoded}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_count_method(
    out: &mut String,
    driver: PyPgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) =
        prepare_params(params, ctx, imports, needs_json_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        escape_percent(&quote_pg_ident(pg_fn_name)),
        placeholders.join(", ")
    );

    let method = py_ident(name);
    let async_kw = if driver.is_async() { "async " } else { "" };
    let await_kw = if driver.is_async() { "await " } else { "" };
    let params_tuple = format_py_tuple(&bind_exprs);

    out.push('\n');
    let _ = writeln!(out, "    {async_kw}def {method}({sig}) -> int:");
    emit_docstring(out, doc, "        ");
    let sql_lit = serde_json::to_string(&sql).expect("string serialization is infallible");
    let _ = writeln!(out, "        _rpcql_sql = {sql_lit}");
    let _ = writeln!(out, "        {async_kw}with self._conn.cursor() as _rpcql_cur:");
    let _ = writeln!(
        out,
        "            {await_kw}_rpcql_cur.execute(_rpcql_sql, {params_tuple})"
    );
    let _ = writeln!(out, "            _rpcql_row = {await_kw}_rpcql_cur.fetchone()");
    out.push_str("        if _rpcql_row is None:\n");
    let _ = writeln!(
        out,
        "            raise RuntimeError(\"rpcql modify `{name}` returned no row\")"
    );
    out.push_str("        return int(_rpcql_row[0])\n");
    Ok(())
}

fn decode_pg_col(index: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let access = format!("_rpcql_row[{index}]");
    let is_bytea_bytes = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name == "bytea" => {
            ctx.config.python_pg_scalar("bytea") == "bytes"
        }
        _ => false,
    };
    if is_bytea_bytes {
        // psycopg2 returns `memoryview` for BYTEA columns; normalize to `bytes`.
        if ty.is_maybe() {
            format!("bytes({access}) if {access} is not None else None")
        } else {
            format!("bytes({access})")
        }
    } else {
        access
    }
}

fn format_py_tuple(items: &[String]) -> String {
    match items.len() {
        0 => "()".to_string(),
        1 => format!("({},)", items[0]),
        _ => format!("({})", items.join(", ")),
    }
}

fn is_jsonb_param(ty: &InterfaceType) -> bool {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { .. } => false,
        InterfaceType::List { inner } => {
            !matches!(inner.unwrap_maybe(), InterfaceType::Scalar { .. })
        }
        _ => true,
    }
}

fn json_scalar_pg_type(ty: &InterfaceType) -> Option<&'static str> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name == "json" => Some("JSON"),
        InterfaceType::Scalar { name } if name == "jsonb" => Some("JSONB"),
        _ => None,
    }
}

fn string_cast_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<(String, String)> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name != "text" => {
            let mapped = ctx.config.python_pg_scalar(name);
            if mapped == "str" {
                Some(("TEXT".to_string(), pg_sql_type_name(name)))
            } else {
                None
            }
        }
        InterfaceType::List { inner } => string_cast_pg_type(inner, ctx)
            .map(|(src, base)| (format!("{src}[]"), format!("{base}[]"))),
        _ => None,
    }
}

fn pg_sql_type_name(scalar: &str) -> String {
    match scalar {
        "bool" => "BOOLEAN".to_string(),
        "int" => "BIGINT".to_string(),
        "float8" => "DOUBLE PRECISION".to_string(),
        "numeric" => "NUMERIC".to_string(),
        "text" => "TEXT".to_string(),
        "bytea" => "BYTEA".to_string(),
        "uuid" => "UUID".to_string(),
        "timestamp" => "TIMESTAMP".to_string(),
        "timestamptz" => "TIMESTAMPTZ".to_string(),
        "date" => "DATE".to_string(),
        "time" => "TIME".to_string(),
        "interval" => "INTERVAL".to_string(),
        "json" => "JSON".to_string(),
        "jsonb" => "JSONB".to_string(),
        "inet" => "INET".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn escape_percent(sql: &str) -> String {
    sql.replace('%', "%%")
}

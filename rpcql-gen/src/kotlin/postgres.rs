use super::{
    emit_json_parser, emit_kdoc, format_kt_type, format_params_sig, kotlin_string_literal,
    kt_ident, kt_param_ident, row_class_name, to_camel_case, KotlinModuleCtx,
    ValueDecoderCollector, ValueDialect,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    companion: &mut String,
    ctx: &GenContext<'_>,
    mod_ctx: KotlinModuleCtx<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<&'static str, String> {
    if ctx.driver != "jdbc" {
        return Err(format!(
            "unsupported Kotlin PostgreSQL driver `{}` (expected `jdbc`)",
            ctx.driver
        ));
    }

    imports.insert("java.sql.Connection".to_string());
    let schema_sql = quote_pg_ident(ctx.pg_schema);
    let mut has_value_queries = false;
    let mut value_decoders = ValueDecoderCollector::new(ValueDialect::Postgres);

    for q in &ctx.interface.queries {
        if let Some(rt) = &q.return_type {
            has_value_queries = true;
            emit_value_method(
                out,
                &schema_sql,
                &q.name,
                &q.pg_fn_name(),
                q.doc.as_deref(),
                &q.params,
                rt,
                ctx,
                mod_ctx,
                imports,
                needs_json_writer,
                &mut value_decoders,
            )?;
        } else {
            emit_rows_method(
                out,
                &schema_sql,
                &q.name,
                &q.pg_fn_name(),
                q.doc.as_deref(),
                &q.params,
                &q.returns.fields,
                RowCardinality::Many,
                ctx,
                mod_ctx,
                imports,
                needs_json_writer,
            )?;
        }
    }

    for m in &ctx.interface.modifications {
        match &m.returns {
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                emit_rows_method(
                    out,
                    &schema_sql,
                    &m.name,
                    &m.pg_fn_name(),
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    mod_ctx,
                    imports,
                    needs_json_writer,
                )?;
            }
            InterfaceModReturn::Count => {
                emit_count_method(
                    out,
                    &schema_sql,
                    &m.name,
                    &m.pg_fn_name(),
                    m.doc.as_deref(),
                    &m.params,
                    ctx,
                    mod_ctx,
                    imports,
                    needs_json_writer,
                )?;
            }
        }
    }

    if has_value_queries {
        emit_json_parser(companion, false, true);
        value_decoders.emit(companion, ctx, mod_ctx, imports, needs_json_writer)?;
    }

    Ok("private val conn: Connection")
}

fn prepare_params(
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    mod_ctx: KotlinModuleCtx<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let sig = format_params_sig(params, ctx, mod_ctx)?;
    let mut placeholders = Vec::with_capacity(params.len());
    let mut bind_stmts = Vec::with_capacity(params.len());

    for (idx, p) in params.iter().enumerate() {
        let pos = idx + 1;
        let pname = kt_param_ident(&to_camel_case(&p.name));
        let nullable = p.ty.is_maybe();

        if is_jsonb_param(&p.ty) {
            *needs_json_writer = true;
            placeholders.push("CAST(? AS JSONB)".to_string());
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR) else _rpcqlPs.setString({pos}, toJson({pname}))"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, toJson({pname}))"));
            }
        } else if let Some(pg_json) = json_scalar_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(? AS {pg_json})"));
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR) else _rpcqlPs.setString({pos}, {pname})"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, {pname})"));
            }
        } else if let InterfaceType::List { inner } = p.ty.unwrap_maybe() {
            let inner_scalar = match inner.unwrap_maybe() {
                InterfaceType::Scalar { name } => name.as_str(),
                _ => "text",
            };
            let (array_pg_name, placeholder) = if let Some(pg_json) = json_scalar_pg_type(inner, ctx)
            {
                (pg_json.to_ascii_lowercase(), format!("CAST(? AS {pg_json}[])"))
            } else if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
                (
                    "text".to_string(),
                    format!("CAST(CAST(? AS {src_ty}) AS {pg_ty})"),
                )
            } else {
                (pg_array_elem_type(inner_scalar), "?".to_string())
            };
            placeholders.push(placeholder);
            let arr_lit = kotlin_string_literal(&array_pg_name);
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.ARRAY) else _rpcqlPs.setArray({pos}, conn.createArrayOf({arr_lit}, {pname}.toTypedArray()))"
                ));
            } else {
                bind_stmts.push(format!(
                    "_rpcqlPs.setArray({pos}, conn.createArrayOf({arr_lit}, {pname}.toTypedArray()))"
                ));
            }
        } else if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(CAST(? AS {src_ty}) AS {pg_ty})"));
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR) else _rpcqlPs.setString({pos}, {pname})"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, {pname})"));
            }
        } else {
            placeholders.push("?".to_string());
            let scalar = match p.ty.unwrap_maybe() {
                InterfaceType::Scalar { name } => name.as_str(),
                _ => "text",
            };
            let mapped = ctx.config.kotlin_pg_scalar(scalar);
            let stmt = match (mapped, nullable) {
                ("Boolean", false) => format!("_rpcqlPs.setBoolean({pos}, {pname})"),
                ("Boolean", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.BOOLEAN) else _rpcqlPs.setBoolean({pos}, {pname})"
                    )
                }
                ("Long", false) => format!("_rpcqlPs.setLong({pos}, {pname})"),
                ("Long", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.BIGINT) else _rpcqlPs.setLong({pos}, {pname})"
                    )
                }
                ("Double", false) => format!("_rpcqlPs.setDouble({pos}, {pname})"),
                ("Double", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.DOUBLE) else _rpcqlPs.setDouble({pos}, {pname})"
                    )
                }
                ("String", false) => format!("_rpcqlPs.setString({pos}, {pname})"),
                ("String", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR) else _rpcqlPs.setString({pos}, {pname})"
                    )
                }
                ("ByteArray", false) => format!("_rpcqlPs.setBytes({pos}, {pname})"),
                ("ByteArray", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARBINARY) else _rpcqlPs.setBytes({pos}, {pname})"
                    )
                }
                _ => format!("_rpcqlPs.setObject({pos}, {pname})"),
            };
            bind_stmts.push(stmt);
        }
    }

    Ok((sig, placeholders, bind_stmts))
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    schema_sql: &str,
    name: &str,
    fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    mod_ctx: KotlinModuleCtx<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, mod_ctx, imports, needs_json_writer)?;

    let mut select_cols = Vec::with_capacity(fields.len());
    for (cname, cty) in fields {
        let qi = quote_pg_ident(cname);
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
        quote_pg_ident(fn_name),
        placeholders.join(", ")
    );

    emit_kdoc(out, doc, "    ");
    let method = kt_ident(&to_camel_case(name));
    let row_name = row_class_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("List<{row_name}>"),
        RowCardinality::Optional => format!("{row_name}?"),
        RowCardinality::One => {
            imports.insert("java.sql.SQLException".to_string());
            row_name.clone()
        }
    };
    let _ = writeln!(out, "    fun {method}({sig}): {ret_ty} {{");
    let _ = writeln!(
        out,
        "        val _rpcqlSql = {}",
        kotlin_string_literal(&sql)
    );
    out.push_str("        return conn.prepareStatement(_rpcqlSql).use { _rpcqlPs ->\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            _rpcqlPs.executeQuery().use { _rpcqlRs ->\n");
    let _ = writeln!(out, "                val _rpcqlOut = ArrayList<{row_name}>()");
    out.push_str("                while (_rpcqlRs.next()) {\n");
    if fields.is_empty() {
        let _ = writeln!(out, "                    _rpcqlOut.add({row_name}())");
    } else {
        let _ = writeln!(out, "                    _rpcqlOut.add({row_name}(");
        let total = fields.len();
        for (idx, (_, cty)) in fields.iter().enumerate() {
            let expr = decode_pg_col(idx + 1, cty, ctx);
            let comma = if idx + 1 < total { "," } else { "" };
            let _ = writeln!(out, "                        {expr}{comma}");
        }
        out.push_str("                    ))\n");
    }
    out.push_str("                }\n");
    match cardinality {
        RowCardinality::Many => {
            out.push_str("                _rpcqlOut\n");
        }
        RowCardinality::Optional => {
            out.push_str("                _rpcqlOut.firstOrNull()\n");
        }
        RowCardinality::One => {
            let err_prefix = kotlin_string_literal(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ));
            let _ = writeln!(
                out,
                "                if (_rpcqlOut.size != 1) throw SQLException({err_prefix} + _rpcqlOut.size)"
            );
            out.push_str("                _rpcqlOut[0]\n");
        }
    }
    out.push_str("            }\n        }\n    }\n\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    schema_sql: &str,
    name: &str,
    fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    ctx: &GenContext<'_>,
    mod_ctx: KotlinModuleCtx<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
    value_decoders: &mut ValueDecoderCollector,
) -> Result<(), String> {
    imports.insert("java.sql.SQLException".to_string());
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, mod_ctx, imports, needs_json_writer)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(fn_name),
        placeholders.join(", ")
    );
    let ret_ty = format_kt_type(return_type, ctx, mod_ctx)?;
    let decode_expr = value_decoders.decode_root_expr(return_type, "_rpcqlVal", ctx, mod_ctx)?;

    emit_kdoc(out, doc, "    ");
    let method = kt_ident(&to_camel_case(name));
    let _ = writeln!(out, "    fun {method}({sig}): {ret_ty} {{");
    let _ = writeln!(
        out,
        "        val _rpcqlSql = {}",
        kotlin_string_literal(&sql)
    );
    out.push_str("        return conn.prepareStatement(_rpcqlSql).use { _rpcqlPs ->\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            _rpcqlPs.executeQuery().use { _rpcqlRs ->\n");
    let _ = writeln!(
        out,
        "                if (!_rpcqlRs.next()) throw SQLException({})",
        kotlin_string_literal(&format!("rpcql query `{name}` returned no row"))
    );
    out.push_str("                val _rpcqlRaw = _rpcqlRs.getString(1)\n");
    out.push_str(
        "                val _rpcqlVal = if (_rpcqlRaw == null) null else JsonParser(_rpcqlRaw).parseValue()\n",
    );
    let _ = writeln!(out, "                {decode_expr}");
    out.push_str("            }\n        }\n    }\n\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_count_method(
    out: &mut String,
    schema_sql: &str,
    name: &str,
    fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    mod_ctx: KotlinModuleCtx<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    imports.insert("java.sql.SQLException".to_string());
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, mod_ctx, imports, needs_json_writer)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(fn_name),
        placeholders.join(", ")
    );

    emit_kdoc(out, doc, "    ");
    let method = kt_ident(&to_camel_case(name));
    let _ = writeln!(out, "    fun {method}({sig}): Long {{");
    let _ = writeln!(
        out,
        "        val _rpcqlSql = {}",
        kotlin_string_literal(&sql)
    );
    out.push_str("        return conn.prepareStatement(_rpcqlSql).use { _rpcqlPs ->\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            _rpcqlPs.executeQuery().use { _rpcqlRs ->\n");
    let _ = writeln!(
        out,
        "                if (!_rpcqlRs.next()) throw SQLException({})",
        kotlin_string_literal(&format!("rpcql modify `{name}` returned no row"))
    );
    out.push_str("                _rpcqlRs.getLong(1)\n            }\n        }\n    }\n\n");
    Ok(())
}

fn decode_pg_col(col: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let nullable = ty.is_maybe();
    let scalar = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return format!("_rpcqlRs.getObject({col})"),
    };
    let mapped = ctx.config.kotlin_pg_scalar(scalar);
    match (mapped, nullable) {
        ("Boolean", false) => format!("_rpcqlRs.getBoolean({col})"),
        ("Boolean", true) => format!("_rpcqlRs.getObject({col}) as Boolean?"),
        ("Long", false) => format!("_rpcqlRs.getLong({col})"),
        ("Long", true) => format!("(_rpcqlRs.getObject({col}) as Number?)?.toLong()"),
        ("Double", false) => format!("_rpcqlRs.getDouble({col})"),
        ("Double", true) => format!("(_rpcqlRs.getObject({col}) as Number?)?.toDouble()"),
        ("String", false) => format!("_rpcqlRs.getString({col})"),
        ("String", true) => format!("_rpcqlRs.getString({col})"),
        ("ByteArray", false) => format!("_rpcqlRs.getBytes({col})"),
        ("ByteArray", true) => format!("_rpcqlRs.getBytes({col})"),
        (other, false) => format!("_rpcqlRs.getObject({col}, {other}::class.java)"),
        (other, true) => format!("_rpcqlRs.getObject({col}, {other}::class.java)"),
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

fn json_scalar_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<&'static str> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name }
            if name == "json" && ctx.config.kotlin_pg_scalar("json") == "String" =>
        {
            Some("JSON")
        }
        InterfaceType::Scalar { name }
            if name == "jsonb" && ctx.config.kotlin_pg_scalar("jsonb") == "String" =>
        {
            Some("JSONB")
        }
        _ => None,
    }
}

fn string_cast_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<(String, String)> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name != "text" => {
            let mapped = ctx.config.kotlin_pg_scalar(name);
            if mapped == "String" {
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

fn pg_array_elem_type(scalar: &str) -> String {
    match scalar {
        "bool" => "boolean".to_string(),
        "int" => "bigint".to_string(),
        "float8" => "float8".to_string(),
        "numeric" => "numeric".to_string(),
        "text" => "text".to_string(),
        "bytea" => "bytea".to_string(),
        "uuid" => "uuid".to_string(),
        "timestamp" => "timestamp".to_string(),
        "timestamptz" => "timestamptz".to_string(),
        "date" => "date".to_string(),
        "time" => "time".to_string(),
        "interval" => "interval".to_string(),
        "json" => "json".to_string(),
        "jsonb" => "jsonb".to_string(),
        "inet" => "inet".to_string(),
        other => other.to_string(),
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

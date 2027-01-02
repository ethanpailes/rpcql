use super::{
    Base64Mode, DecodeNeeds, ModuleLayout, emit_javadoc, emit_json_parser, emit_value_decoders,
    format_decode_expr, format_java_type, format_params_sig, java_ident, java_param_ident,
    java_string_literal, row_record_name, to_camel_case,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    if ctx.driver != "jdbc" {
        return Err(format!(
            "unsupported Java PostgreSQL driver `{}` (expected `jdbc`)",
            ctx.driver
        ));
    }

    imports.insert("java.sql.Connection".to_string());
    if !ctx.interface.queries.is_empty() || !ctx.interface.modifications.is_empty() {
        imports.insert("java.sql.PreparedStatement".to_string());
        imports.insert("java.sql.ResultSet".to_string());
        imports.insert("java.sql.SQLException".to_string());
    }

    out.push_str("    private final Connection conn;\n\n");
    let _ = writeln!(
        out,
        "    public {client_name}(Connection conn) {{\n        this.conn = Objects.requireNonNull(conn, \"conn\");\n    }}\n"
    );

    let schema_sql = quote_pg_ident(ctx.pg_schema);
    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    let mut needs_value_parser = false;
    let mut decode_needs = DecodeNeeds::default();

    for q in &ctx.interface.queries {
        let fn_name = q.pg_fn_name();
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                &schema_sql,
                &q.name,
                &fn_name,
                q.doc.as_deref(),
                &q.params,
                rt,
                ctx,
                layout,
                imports,
                needs_json_writer,
                &mut needs_value_parser,
                &mut decode_needs,
            )?;
            continue;
        }
        emit_rows_method(
            out,
            &schema_sql,
            &q.name,
            &fn_name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
            RowCardinality::Many,
            ctx,
            layout,
            imports,
            needs_json_writer,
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
                    &schema_sql,
                    &m.name,
                    &fn_name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    layout,
                    imports,
                    needs_json_writer,
                )?;
            }
            InterfaceModReturn::Count => {
                emit_count_method(
                    out,
                    &schema_sql,
                    &m.name,
                    &fn_name,
                    m.doc.as_deref(),
                    &m.params,
                    ctx,
                    layout,
                    imports,
                    needs_json_writer,
                )?;
            }
        }
    }

    if has_value_queries {
        emit_value_decoders(
            out,
            ctx,
            layout,
            imports,
            needs_json_writer,
            &mut decode_needs,
        )?;
        if needs_value_parser {
            emit_json_parser(out, imports, Base64Mode::None, true);
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
    needs_value_parser: &mut bool,
    decode_needs: &mut DecodeNeeds,
) -> Result<(), String> {
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, layout, imports, needs_json_writer)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    emit_javadoc(out, doc, "    ");
    let method = java_ident(&to_camel_case(name));
    let is_unit = matches!(return_type, InterfaceType::Unit);
    let ret_ty = if is_unit {
        "void".to_string()
    } else {
        format_java_type(return_type, false, ctx, layout, imports)?
    };
    let _ = writeln!(
        out,
        "    public {ret_ty} {method}({sig}) throws SQLException {{"
    );
    let _ = writeln!(out, "        String _rpcqlSql = {};", java_string_literal(&sql));
    out.push_str("        try (PreparedStatement _rpcqlPs = conn.prepareStatement(_rpcqlSql)) {\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            try (ResultSet _rpcqlRs = _rpcqlPs.executeQuery()) {\n");
    let _ = writeln!(
        out,
        "                if (!_rpcqlRs.next()) {{\n                    throw new SQLException({});\n                }}",
        java_string_literal(&format!("rpcql query `{name}` returned no row"))
    );
    if !is_unit {
        *needs_value_parser = true;
        out.push_str("                String _rpcqlRaw = _rpcqlRs.getString(1);\n");
        out.push_str("                Object _rpcqlVal = _rpcqlRaw == null ? null : new JsonParser(_rpcqlRaw).parseValue();\n");
        let mut var_counter = 0usize;
        let expr = format_decode_expr(
            return_type,
            "_rpcqlVal",
            false,
            ctx,
            &mut var_counter,
            decode_needs,
        )?;
        let _ = writeln!(out, "                return {expr};");
    }
    out.push_str("            }\n        }\n    }\n\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_params(
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let sig = format_params_sig(params, ctx, layout, imports)?;
    let mut placeholders = Vec::with_capacity(params.len());
    let mut bind_stmts = Vec::with_capacity(params.len());

    for (idx, p) in params.iter().enumerate() {
        let pos = idx + 1;
        let pname = java_param_ident(&to_camel_case(&p.name));
        let nullable = p.ty.is_maybe();

        if is_jsonb_param(&p.ty) {
            *needs_json_writer = true;
            placeholders.push("CAST(? AS JSONB)".to_string());
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR); else _rpcqlPs.setString({pos}, toJson({pname}));"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, toJson({pname}));"));
            }
        } else if let Some(pg_json) = json_scalar_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(? AS {pg_json})"));
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR); else _rpcqlPs.setString({pos}, {pname});"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, {pname});"));
            }
        } else if let InterfaceType::List { inner } = p.ty.unwrap_maybe() {
            let inner_scalar = match inner.unwrap_maybe() {
                InterfaceType::Scalar { name } => name.as_str(),
                _ => "text",
            };
            let (array_pg_name, placeholder) = if let Some(pg_json) = json_scalar_pg_type(inner, ctx) {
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
            let arr_lit = java_string_literal(&array_pg_name);
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.ARRAY); else _rpcqlPs.setArray({pos}, conn.createArrayOf({arr_lit}, {pname}.toArray()));"
                ));
            } else {
                bind_stmts.push(format!(
                    "_rpcqlPs.setArray({pos}, conn.createArrayOf({arr_lit}, {pname} == null ? new Object[0] : {pname}.toArray()));"
                ));
            }
        } else if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(CAST(? AS {src_ty}) AS {pg_ty})"));
            if nullable {
                imports.insert("java.sql.Types".to_string());
                bind_stmts.push(format!(
                    "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR); else _rpcqlPs.setString({pos}, {pname});"
                ));
            } else {
                bind_stmts.push(format!("_rpcqlPs.setString({pos}, {pname});"));
            }
        } else {
            placeholders.push("?".to_string());
            let scalar = match p.ty.unwrap_maybe() {
                InterfaceType::Scalar { name } => name.as_str(),
                _ => "text",
            };
            let mapped = ctx.config.java_pg_scalar(scalar);
            let stmt = match (mapped, nullable) {
                ("boolean", false) => format!("_rpcqlPs.setBoolean({pos}, {pname});"),
                ("boolean", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.BOOLEAN); else _rpcqlPs.setBoolean({pos}, {pname});"
                    )
                }
                ("long", false) => format!("_rpcqlPs.setLong({pos}, {pname});"),
                ("long", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.BIGINT); else _rpcqlPs.setLong({pos}, {pname});"
                    )
                }
                ("double", false) => format!("_rpcqlPs.setDouble({pos}, {pname});"),
                ("double", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.DOUBLE); else _rpcqlPs.setDouble({pos}, {pname});"
                    )
                }
                ("String", false) => format!("_rpcqlPs.setString({pos}, {pname});"),
                ("String", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARCHAR); else _rpcqlPs.setString({pos}, {pname});"
                    )
                }
                ("byte[]", false) => format!("_rpcqlPs.setBytes({pos}, {pname});"),
                ("byte[]", true) => {
                    imports.insert("java.sql.Types".to_string());
                    format!(
                        "if ({pname} == null) _rpcqlPs.setNull({pos}, Types.VARBINARY); else _rpcqlPs.setBytes({pos}, {pname});"
                    )
                }
                _ => format!("_rpcqlPs.setObject({pos}, {pname});"),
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
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    imports.insert("java.util.ArrayList".to_string());
    imports.insert("java.util.List".to_string());
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, layout, imports, needs_json_writer)?;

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
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    emit_javadoc(out, doc, "    ");
    let method = java_ident(&to_camel_case(name));
    let row_name = row_record_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("List<{row_name}>"),
        RowCardinality::Optional | RowCardinality::One => row_name.clone(),
    };
    let _ = writeln!(
        out,
        "    public {ret_ty} {method}({sig}) throws SQLException {{"
    );
    let _ = writeln!(out, "        String _rpcqlSql = {};", java_string_literal(&sql));
    out.push_str("        try (PreparedStatement _rpcqlPs = conn.prepareStatement(_rpcqlSql)) {\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            try (ResultSet _rpcqlRs = _rpcqlPs.executeQuery()) {\n");
    let _ = writeln!(
        out,
        "                List<{row_name}> _rpcqlOut = new ArrayList<>();"
    );
    out.push_str("                while (_rpcqlRs.next()) {\n");
    if fields.is_empty() {
        let _ = writeln!(out, "                    _rpcqlOut.add(new {row_name}());");
    } else {
        let _ = writeln!(out, "                    _rpcqlOut.add(new {row_name}(");
        let total = fields.len();
        for (idx, (_, cty)) in fields.iter().enumerate() {
            let expr = decode_pg_col(idx + 1, cty, ctx);
            let comma = if idx + 1 < total { "," } else { "" };
            let _ = writeln!(out, "                        {expr}{comma}");
        }
        out.push_str("                    ));\n");
    }
    out.push_str("                }\n");
    match cardinality {
        RowCardinality::Many => {
            out.push_str("                return _rpcqlOut;\n");
        }
        RowCardinality::Optional => {
            out.push_str("                return _rpcqlOut.isEmpty() ? null : _rpcqlOut.get(0);\n");
        }
        RowCardinality::One => {
            let err_prefix = java_string_literal(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ));
            out.push_str("                if (_rpcqlOut.size() != 1) {\n");
            let _ = writeln!(
                out,
                "                    throw new SQLException({err_prefix} + _rpcqlOut.size());"
            );
            out.push_str("                }\n");
            out.push_str("                return _rpcqlOut.get(0);\n");
        }
    }
    out.push_str("            }\n        }\n    }\n\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_count_method(
    out: &mut String,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_stmts) =
        prepare_params(params, ctx, layout, imports, needs_json_writer)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    emit_javadoc(out, doc, "    ");
    let method = java_ident(&to_camel_case(name));
    let _ = writeln!(out, "    public long {method}({sig}) throws SQLException {{");
    let _ = writeln!(out, "        String _rpcqlSql = {};", java_string_literal(&sql));
    out.push_str("        try (PreparedStatement _rpcqlPs = conn.prepareStatement(_rpcqlSql)) {\n");
    for stmt in &bind_stmts {
        let _ = writeln!(out, "            {stmt}");
    }
    out.push_str("            try (ResultSet _rpcqlRs = _rpcqlPs.executeQuery()) {\n");
    let _ = writeln!(
        out,
        "                if (!_rpcqlRs.next()) {{\n                    throw new SQLException({});\n                }}",
        java_string_literal(&format!("rpcql modify `{name}` returned no row"))
    );
    out.push_str("                return _rpcqlRs.getLong(1);\n            }\n        }\n    }\n\n");
    Ok(())
}

fn decode_pg_col(col: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let nullable = ty.is_maybe();
    let scalar = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return format!("_rpcqlRs.getObject({col})"),
    };
    let mapped = ctx.config.java_pg_scalar(scalar);
    match (mapped, nullable) {
        ("boolean", false) => format!("_rpcqlRs.getBoolean({col})"),
        ("boolean", true) => format!("_rpcqlRs.getObject({col}, Boolean.class)"),
        ("long", false) => format!("_rpcqlRs.getLong({col})"),
        ("long", true) => format!("_rpcqlRs.getObject({col}, Long.class)"),
        ("double", false) => format!("_rpcqlRs.getDouble({col})"),
        ("double", true) => format!("_rpcqlRs.getObject({col}, Double.class)"),
        ("String", _) => format!("_rpcqlRs.getString({col})"),
        ("byte[]", _) => format!("_rpcqlRs.getBytes({col})"),
        (other, _) => format!("_rpcqlRs.getObject({col}, {other}.class)"),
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
        InterfaceType::Scalar { name } if name == "json" && ctx.config.java_pg_scalar("json") == "String" => Some("JSON"),
        InterfaceType::Scalar { name } if name == "jsonb" && ctx.config.java_pg_scalar("jsonb") == "String" => Some("JSONB"),
        _ => None,
    }
}

fn string_cast_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<(String, String)> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name != "text" => {
            let mapped = ctx.config.java_pg_scalar(name);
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

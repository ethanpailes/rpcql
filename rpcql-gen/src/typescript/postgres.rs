use super::{
    emit_jsdoc, format_params_sig, format_ts_type, row_interface_name, to_camel_case,
    ts_method_name, ts_param_ident, ts_prop_name, ts_string_literal, ValueDecoder,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::BTreeMap;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    needs_json_helper: &mut bool,
    decoder: &mut ValueDecoder,
) -> Result<(), String> {
    if ctx.driver != "pg" {
        return Err(format!(
            "unsupported TypeScript PostgreSQL driver `{}` (expected `pg`)",
            ctx.driver
        ));
    }

    out.push_str(concat!(
        "export interface QueryResult<R = Record<string, unknown>> {\n",
        "  readonly rows: readonly R[];\n",
        "}\n\n",
        "/** Satisfied by `pg.Client`, `pg.Pool`, and `pg.PoolClient`. */\n",
        "export interface Queryable {\n",
        "  query(text: string, values?: readonly unknown[]): Promise<QueryResult>;\n",
        "}\n\n",
    ));

    let _ = writeln!(out, "export class {client_name} {{");
    out.push_str(concat!(
        "  readonly #db: Queryable;\n",
        "\n",
        "  constructor(db: Queryable) {\n",
        "    this.#db = db;\n",
        "  }\n",
    ));

    let schema_sql = quote_pg_ident(ctx.pg_schema);

    for q in &ctx.interface.queries {
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                &schema_sql,
                &q.name,
                &q.pg_fn_name(),
                q.doc.as_deref(),
                &q.params,
                rt,
                ctx,
                needs_json_helper,
                decoder,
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
                needs_json_helper,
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
                    needs_json_helper,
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
                    needs_json_helper,
                )?;
            }
        }
    }

    out.push_str("}\n\n");
    Ok(())
}

fn prepare_params(
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    needs_json_helper: &mut bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let sig = format_params_sig(params, ctx)?;
    let mut placeholders = Vec::with_capacity(params.len());
    let mut bind_exprs = Vec::with_capacity(params.len());

    for (idx, p) in params.iter().enumerate() {
        let ph = format!("${}", idx + 1);
        let pname = ts_param_ident(&to_camel_case(&p.name));
        let nullable = p.ty.is_maybe();

        if is_jsonb_param(&p.ty) {
            *needs_json_helper = true;
            placeholders.push(format!("CAST({ph} AS JSONB)"));
            if nullable {
                bind_exprs.push(format!("{pname} === null ? null : _rpcqlStringify({pname})"));
            } else {
                bind_exprs.push(format!("_rpcqlStringify({pname})"));
            }
        } else if let Some(pg_json) = json_scalar_pg_type(&p.ty) {
            placeholders.push(format!("CAST({ph} AS {pg_json})"));
            if nullable {
                bind_exprs.push(format!("{pname} === null ? null : JSON.stringify({pname})"));
            } else {
                bind_exprs.push(format!("JSON.stringify({pname})"));
            }
        } else if let InterfaceType::List { inner } = p.ty.unwrap_maybe()
            && let Some(pg_json) = json_scalar_pg_type(inner)
        {
            placeholders.push(format!("CAST({ph} AS {pg_json}[])"));
            let map_expr = if inner.is_maybe() {
                format!("{pname}.map((_item) => _item === null ? null : JSON.stringify(_item))")
            } else {
                format!("{pname}.map((_item) => JSON.stringify(_item))")
            };
            if nullable {
                bind_exprs.push(format!("{pname} === null ? null : {map_expr}"));
            } else {
                bind_exprs.push(map_expr);
            }
        } else if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
            placeholders.push(format!("CAST(CAST({ph} AS {src_ty}) AS {pg_ty})"));
            bind_exprs.push(pname);
        } else {
            placeholders.push(ph);
            bind_exprs.push(pname);
        }
    }

    Ok((sig, placeholders, bind_exprs))
}

#[derive(Clone, Copy)]
enum PgJsonbParseMode {
    Strict,
    Try,
    None,
}

fn pg_jsonb_parse_mode(ty: &InterfaceType, ctx: &GenContext<'_>) -> PgJsonbParseMode {
    match ty {
        InterfaceType::Maybe { inner } => pg_jsonb_parse_mode(inner, ctx),
        InterfaceType::Struct { .. }
        | InterfaceType::List { .. }
        | InterfaceType::Tuple { .. }
        | InterfaceType::Unit
        | InterfaceType::Record { .. }
        | InterfaceType::Rel { .. } => PgJsonbParseMode::Strict,
        InterfaceType::Scalar { name } => match ctx.config.ts_pg_scalar(name) {
            "boolean" | "number" | "bigint" => PgJsonbParseMode::Strict,
            "Uint8Array" if name == "bytea" => PgJsonbParseMode::Try,
            _ => PgJsonbParseMode::None,
        },
        InterfaceType::Enum { .. } | InterfaceType::TypeParam { .. } => PgJsonbParseMode::Try,
    }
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
    needs_json_helper: &mut bool,
    decoder: &mut ValueDecoder,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) = prepare_params(params, ctx, needs_json_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({}) AS _val",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let method = ts_method_name(name);
    let ret_ty = format_ts_type(return_type, ctx)?;
    let _ = writeln!(out, "  async {method}({sig}): Promise<{ret_ty}> {{");
    let _ = writeln!(out, "    const _rpcqlSql = {};", ts_string_literal(&sql));
    let _ = writeln!(
        out,
        "    const _rpcqlRes = await this.#db.query(_rpcqlSql, [{}]);",
        bind_exprs.join(", ")
    );
    out.push_str("    const _rpcqlRow = _rpcqlRes.rows[0];\n");
    let _ = writeln!(
        out,
        "    if (_rpcqlRow === undefined) throw new Error({});",
        ts_string_literal(&format!("rpcql query `{name}` returned no row"))
    );
    let decode_expr = decoder.decode_expr(return_type, "_rpcqlVal", ctx)?;
    if decode_expr.contains("_rpcqlVal") {
        match pg_jsonb_parse_mode(return_type, ctx) {
            PgJsonbParseMode::Strict => {
                out.push_str("    let _rpcqlVal: unknown = _rpcqlRow[\"_val\"];\n");
                out.push_str(
                    "    if (typeof _rpcqlVal === \"string\") _rpcqlVal = JSON.parse(_rpcqlVal);\n",
                );
            }
            PgJsonbParseMode::Try => {
                out.push_str("    let _rpcqlVal: unknown = _rpcqlRow[\"_val\"];\n");
                out.push_str("    if (typeof _rpcqlVal === \"string\") {\n");
                out.push_str("      try {\n");
                out.push_str("        _rpcqlVal = JSON.parse(_rpcqlVal);\n");
                out.push_str("      } catch {\n");
                out.push_str("        // Value was already parsed by `pg`.\n");
                out.push_str("      }\n");
                out.push_str("    }\n");
            }
            PgJsonbParseMode::None => {
                out.push_str("    const _rpcqlVal: unknown = _rpcqlRow[\"_val\"];\n");
            }
        }
    }
    let _ = writeln!(out, "    return {decode_expr};\n  }}");
    Ok(())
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
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) = prepare_params(params, ctx, needs_json_helper)?;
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

    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let method = ts_method_name(name);
    let row_name = row_interface_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("{row_name}[]"),
        RowCardinality::Optional => format!("{row_name} | null"),
        RowCardinality::One => row_name.clone(),
    };
    let lead = match cardinality {
        RowCardinality::Many => "return",
        RowCardinality::Optional | RowCardinality::One => "const _rpcqlRows =",
    };
    let _ = writeln!(out, "  async {method}({sig}): Promise<{ret_ty}> {{");
    let _ = writeln!(out, "    const _rpcqlSql = {};", ts_string_literal(&sql));
    let _ = writeln!(
        out,
        "    const _rpcqlRes = await this.#db.query(_rpcqlSql, [{}]);",
        bind_exprs.join(", ")
    );
    if fields.is_empty() {
        let _ = writeln!(out, "    {lead} _rpcqlRes.rows.map((): {row_name} => ({{}}));");
    } else {
        let _ = writeln!(
            out,
            "    {lead} _rpcqlRes.rows.map((_rpcqlRow): {row_name} => ({{"
        );
        for (cname, cty) in fields {
            let prop = ts_prop_name(cname);
            let expr = decode_pg_col(cname, cty, ctx);
            let _ = writeln!(out, "      {prop}: {expr},");
        }
        out.push_str("    }));\n");
    }
    match cardinality {
        RowCardinality::Many => {}
        RowCardinality::Optional => {
            out.push_str("    return _rpcqlRows[0] ?? null;\n");
        }
        RowCardinality::One => {
            let err_prefix = ts_string_literal(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ));
            out.push_str("    const _rpcqlFirst = _rpcqlRows[0];\n");
            out.push_str("    if (_rpcqlRows.length !== 1 || _rpcqlFirst === undefined) {\n");
            let _ = writeln!(
                out,
                "      throw new Error({err_prefix} + String(_rpcqlRows.length));"
            );
            out.push_str("    }\n");
            out.push_str("    return _rpcqlFirst;\n");
        }
    }
    out.push_str("  }\n");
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
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, bind_exprs) = prepare_params(params, ctx, needs_json_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({}) AS \"__count\"",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let method = ts_method_name(name);
    let _ = writeln!(out, "  async {method}({sig}): Promise<number> {{");
    let _ = writeln!(out, "    const _rpcqlSql = {};", ts_string_literal(&sql));
    let _ = writeln!(
        out,
        "    const _rpcqlRes = await this.#db.query(_rpcqlSql, [{}]);",
        bind_exprs.join(", ")
    );
    out.push_str("    const _rpcqlRow = _rpcqlRes.rows[0];\n");
    let _ = writeln!(
        out,
        "    if (_rpcqlRow === undefined) throw new Error({});",
        ts_string_literal(&format!("rpcql modify `{name}` returned no row"))
    );
    out.push_str("    return Number(_rpcqlRow[\"__count\"]);\n  }\n");
    Ok(())
}

fn decode_pg_col(cname: &str, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let access = format!("_rpcqlRow[{}]", ts_string_literal(cname));
    let nullable = ty.is_maybe();
    let scalar = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return access,
    };
    let mapped = ctx.config.ts_pg_scalar(scalar);
    // `pg` returns BIGINT (int8) as a string by default; coerce to `number` (or `bigint`).
    match (mapped, nullable) {
        ("number", false) => format!("Number({access})"),
        ("number", true) => format!("{access} === null ? null : Number({access})"),
        ("bigint", false) => format!("BigInt({access} as number | string | bigint)"),
        ("bigint", true) => {
            format!("{access} === null ? null : BigInt({access} as number | string | bigint)")
        }
        (_, false) => format!("{access} as {mapped}"),
        (_, true) => format!("{access} as {mapped} | null"),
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
            let mapped = ctx.config.ts_pg_scalar(name);
            if mapped == "string" {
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

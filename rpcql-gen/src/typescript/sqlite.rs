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
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported TypeScript SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json_init = match ctx.shared_module_expr {
        Some(expr) => expr.to_string(),
        None => {
            let module_json = ctx.module_json.ok_or_else(|| {
                "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                    .to_string()
            })?;
            ts_string_literal(module_json)
        }
    };

    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());

    out.push_str(concat!(
        "/** Satisfied by `Database` and `Transaction` from `rpcqlsqlite`. */\n",
        "export interface Executor {\n",
        "  queryJson(moduleJson: string, query: string, argsJson: string): string;\n",
    ));
    if has_value_queries {
        out.push_str(
            "  queryValueJson(moduleJson: string, query: string, argsJson: string): string;\n",
        );
    }
    out.push_str(concat!(
        "  modCountJson(moduleJson: string, modify: string, argsJson: string): number;\n",
        "  modRowsJson(moduleJson: string, modify: string, argsJson: string): string;\n",
        "}\n\n",
    ));

    let _ = writeln!(out, "const _RPCQL_MODULE_JSON: string = {module_json_init};\n");

    let _ = writeln!(out, "export class {client_name} {{");
    out.push_str(concat!(
        "  readonly #executor: Executor;\n",
        "\n",
        "  constructor(executor: Executor) {\n",
        "    this.#executor = executor;\n",
        "  }\n",
    ));

    for q in &ctx.interface.queries {
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                &q.name,
                &q.runtime_name(),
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
                "queryJson",
                &q.name,
                &q.runtime_name(),
                q.doc.as_deref(),
                &q.params,
                &q.returns.fields,
                RowCardinality::Many,
                ctx,
                needs_json_helper,
                &mut decoder.needs_base64,
            )?;
        }
    }

    for m in &ctx.interface.modifications {
        match &m.returns {
            InterfaceModReturn::Count => {
                out.push('\n');
                emit_jsdoc(out, m.doc.as_deref(), "  ");
                let sig = format_params_sig(&m.params, ctx)?;
                let method = ts_method_name(&m.name);
                let _ = writeln!(out, "  {method}({sig}): number {{");
                let args_expr = format_args_expr(&m.params, needs_json_helper);
                let _ = writeln!(
                    out,
                    "    return this.#executor.modCountJson(_RPCQL_MODULE_JSON, {}, {args_expr});",
                    ts_string_literal(&m.runtime_name())
                );
                out.push_str("  }\n");
            }
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                emit_rows_method(
                    out,
                    "modRowsJson",
                    &m.name,
                    &m.runtime_name(),
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    needs_json_helper,
                    &mut decoder.needs_base64,
                )?;
            }
        }
    }

    out.push_str("}\n\n");

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    name: &str,
    runtime_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    ctx: &GenContext<'_>,
    needs_json_helper: &mut bool,
    decoder: &mut ValueDecoder,
) -> Result<(), String> {
    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let sig = format_params_sig(params, ctx)?;
    let method = ts_method_name(name);
    let ret_ty = format_ts_type(return_type, ctx)?;
    let _ = writeln!(out, "  {method}({sig}): {ret_ty} {{");
    let args_expr = format_args_expr(params, needs_json_helper);
    let decode_expr = decoder.decode_expr(return_type, "_rpcqlVal", ctx)?;
    if decode_expr.contains("_rpcqlVal") {
        let _ = writeln!(
            out,
            "    const _rpcqlRaw = this.#executor.queryValueJson(_RPCQL_MODULE_JSON, {}, {args_expr});",
            ts_string_literal(runtime_name)
        );
        out.push_str("    const _rpcqlVal: unknown = JSON.parse(_rpcqlRaw);\n");
        let _ = writeln!(out, "    return {decode_expr};");
    } else {
        let _ = writeln!(
            out,
            "    this.#executor.queryValueJson(_RPCQL_MODULE_JSON, {}, {args_expr});",
            ts_string_literal(runtime_name)
        );
        let _ = writeln!(out, "    return {decode_expr};");
    }
    out.push_str("  }\n");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    exec_method: &str,
    name: &str,
    runtime_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    needs_json_helper: &mut bool,
    needs_base64: &mut bool,
) -> Result<(), String> {
    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let sig = format_params_sig(params, ctx)?;
    let method = ts_method_name(name);
    let row_name = row_interface_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("{row_name}[]"),
        RowCardinality::Optional => format!("{row_name} | null"),
        RowCardinality::One => row_name.clone(),
    };
    let _ = writeln!(out, "  {method}({sig}): {ret_ty} {{");
    let args_expr = format_args_expr(params, needs_json_helper);
    let _ = writeln!(
        out,
        "    const _rpcqlRaw = this.#executor.{exec_method}(_RPCQL_MODULE_JSON, {}, {args_expr});",
        ts_string_literal(runtime_name)
    );

    let mut needs_map = false;
    for cty in fields.values() {
        if let InterfaceType::Scalar { name: sname } = cty.unwrap_maybe() {
            let mapped = ctx.config.ts_sqlite_scalar(sname)?;
            if (sname == "blob" && mapped == "Uint8Array") || mapped == "bigint" {
                needs_map = true;
            }
        }
    }

    if matches!(cardinality, RowCardinality::Many) {
        if !needs_map {
            let _ = writeln!(out, "    return JSON.parse(_rpcqlRaw) as {row_name}[];");
        } else {
            out.push_str(
                "    const _rpcqlRows = JSON.parse(_rpcqlRaw) as Record<string, unknown>[];\n",
            );
            let _ = writeln!(out, "    return _rpcqlRows.map((_rpcqlRow): {row_name} => ({{");
            for (cname, cty) in fields {
                let prop = ts_prop_name(cname);
                let expr = decode_row_field(cname, cty, ctx, needs_base64)?;
                let _ = writeln!(out, "      {prop}: {expr},");
            }
            out.push_str("    }));\n");
        }
    } else {
        if !needs_map {
            let _ = writeln!(
                out,
                "    const _rpcqlRows = JSON.parse(_rpcqlRaw) as {row_name}[];"
            );
        } else {
            let _ = writeln!(
                out,
                "    const _rpcqlRows = (JSON.parse(_rpcqlRaw) as Record<string, unknown>[]).map((_rpcqlRow): {row_name} => ({{"
            );
            for (cname, cty) in fields {
                let prop = ts_prop_name(cname);
                let expr = decode_row_field(cname, cty, ctx, needs_base64)?;
                let _ = writeln!(out, "      {prop}: {expr},");
            }
            out.push_str("    }));\n");
        }
        match cardinality {
            RowCardinality::Many => unreachable!(),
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
    }
    out.push_str("  }\n");
    Ok(())
}

fn format_args_expr(params: &[InterfaceField], needs_json_helper: &mut bool) -> String {
    if params.is_empty() {
        return "\"[]\"".to_string();
    }
    *needs_json_helper = true;
    let items: Vec<String> = params
        .iter()
        .map(|p| ts_param_ident(&to_camel_case(&p.name)))
        .collect();
    format!("_rpcqlStringify([{}])", items.join(", "))
}

fn decode_row_field(
    cname: &str,
    ty: &InterfaceType,
    ctx: &GenContext<'_>,
    needs_base64: &mut bool,
) -> Result<String, String> {
    let access = format!("_rpcqlRow[{}]", ts_string_literal(cname));
    let nullable = ty.is_maybe();
    let scalar_name = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return Ok(access),
    };
    let mapped = ctx.config.ts_sqlite_scalar(scalar_name)?;
    let expr = match (scalar_name, mapped, nullable) {
        ("blob", "Uint8Array", false) => {
            *needs_base64 = true;
            format!("_rpcqlDecodeBase64({access} as string)")
        }
        ("blob", "Uint8Array", true) => {
            *needs_base64 = true;
            format!("{access} === null ? null : _rpcqlDecodeBase64({access} as string)")
        }
        (_, "bigint", false) => format!("BigInt({access} as number | string)"),
        (_, "bigint", true) => {
            format!("{access} === null ? null : BigInt({access} as number | string)")
        }
        (_, other, false) => format!("{access} as {other}"),
        (_, other, true) => format!("{access} as {other} | null"),
    };
    Ok(expr)
}

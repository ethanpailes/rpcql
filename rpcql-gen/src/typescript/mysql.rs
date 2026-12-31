use super::{
    emit_jsdoc, format_params_sig, format_ts_type, row_interface_name, to_camel_case,
    ts_param_ident, ts_prop_name, ts_string_literal, ValueDecoder,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    needs_json_helper: &mut bool,
    decoder: &mut ValueDecoder,
) -> Result<(), String> {
    if ctx.driver != "mysql2" {
        return Err(format!(
            "unsupported TypeScript MySQL driver `{}` (expected `mysql2`)",
            ctx.driver
        ));
    }
    let module_json_init = match ctx.shared_module_expr {
        Some(expr) => expr.to_string(),
        None => {
            let module_json = ctx.module_json.ok_or_else(|| {
                "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                    .to_string()
            })?;
            ts_string_literal(module_json)
        }
    };
    for m in &ctx.interface.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            return Err(format!(
                "modify `{}` uses `.returning(...)`, but MySQL does not support INSERT/UPDATE ... RETURNING",
                m.name
            ));
        }
    }

    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    let mut needs_splice = false;

    out.push_str(concat!(
        "/** Satisfied by `mysql2/promise` `Connection` and `Pool`. */\n",
        "export interface Queryable {\n",
        "  query(sql: string, values?: readonly unknown[]): Promise<readonly [unknown, unknown]>;\n",
        "}\n\n",
        "export interface PlannedSql {\n",
        "  readonly sql: string;\n",
        "  readonly params: readonly unknown[];\n",
        "}\n\n",
    ));
    if has_value_queries {
        out.push_str(concat!(
            "export interface PlannedQuerySlot {\n",
            "  readonly sql: PlannedSql;\n",
            "  readonly cardinality: \"many\" | \"optional\" | \"one\";\n",
            "}\n\n",
            "export interface PlannedQueryValue {\n",
            "  readonly queries: readonly PlannedQuerySlot[];\n",
            "  readonly template: unknown;\n",
            "}\n\n",
        ));
    }
    out.push_str(concat!(
        "export interface ColumnInfo {\n",
        "  readonly table: string;\n",
        "  readonly column: string;\n",
        "  readonly data_type: string;\n",
        "  readonly column_type: string;\n",
        "  readonly not_null: boolean;\n",
        "}\n\n",
        "/** Satisfied by the `rpcqlmysql` module namespace (`import * as planner from \"rpcqlmysql\"`). */\n",
        "export interface Planner {\n",
        "  introspectSql(): string;\n",
        "  planQuery(moduleJson: string, query: string, argsJson: string): PlannedSql;\n",
    ));
    if has_value_queries {
        out.push_str(
            "  planQueryValue(moduleJson: string, query: string, argsJson: string): PlannedQueryValue;\n",
        );
    }
    out.push_str(concat!(
        "  planMod(moduleJson: string, modify: string, argsJson: string): PlannedSql | null;\n",
        "  verifySchema(moduleJson: string, columns: readonly ColumnInfo[]): void;\n",
        "}\n\n",
    ));

    let _ = writeln!(out, "const _RPCQL_MODULE_JSON: string = {module_json_init};\n");

    let _ = writeln!(out, "export class {client_name} {{");
    out.push_str(concat!(
        "  readonly #db: Queryable;\n",
        "  readonly #planner: Planner;\n",
        "\n",
        "  constructor(db: Queryable, planner: Planner) {\n",
        "    this.#db = db;\n",
        "    this.#planner = planner;\n",
        "  }\n",
        "\n",
        "  /** Verifies the module's referenced schema against the live MySQL database. */\n",
        "  async verifySchema(): Promise<void> {\n",
        "    const [_rpcqlRaw] = await this.#db.query(this.#planner.introspectSql());\n",
        "    const _rpcqlRows = _rpcqlRaw as readonly Record<string, unknown>[];\n",
        "    const _rpcqlCols: ColumnInfo[] = _rpcqlRows.map((_rpcqlRow) => ({\n",
        "      table: String(_rpcqlRow[\"table\"]),\n",
        "      column: String(_rpcqlRow[\"column\"]),\n",
        "      data_type: String(_rpcqlRow[\"data_type\"]),\n",
        "      column_type: String(_rpcqlRow[\"column_type\"]),\n",
        "      not_null: Boolean(_rpcqlRow[\"not_null\"]),\n",
        "    }));\n",
        "    this.#planner.verifySchema(_RPCQL_MODULE_JSON, _rpcqlCols);\n",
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
                &mut needs_splice,
            )?;
            continue;
        }
        out.push('\n');
        emit_jsdoc(out, q.doc.as_deref(), "  ");
        let sig = format_params_sig(&q.params, ctx)?;
        let method = ts_prop_name(&to_camel_case(&q.name));
        let row_name = row_interface_name(&q.name);
        let _ = writeln!(out, "  async {method}({sig}): Promise<{row_name}[]> {{");
        let args_expr = format_args_expr(&q.params, needs_json_helper);
        let _ = writeln!(
            out,
            "    const _rpcqlPlan = this.#planner.planQuery(_RPCQL_MODULE_JSON, {}, {args_expr});",
            ts_string_literal(&q.runtime_name())
        );
        out.push_str(
            "    const [_rpcqlRaw] = await this.#db.query(_rpcqlPlan.sql, _rpcqlPlan.params);\n",
        );
        out.push_str("    const _rpcqlRows = _rpcqlRaw as readonly Record<string, unknown>[];\n");
        let _ = writeln!(out, "    return _rpcqlRows.map((_rpcqlRow): {row_name} => ({{");
        for (cname, cty) in &q.returns.fields {
            let prop = ts_prop_name(cname);
            let expr = decode_row_field(cname, cty, ctx);
            let _ = writeln!(out, "      {prop}: {expr},");
        }
        out.push_str("    }));\n  }\n");
    }

    for m in &ctx.interface.modifications {
        out.push('\n');
        emit_jsdoc(out, m.doc.as_deref(), "  ");
        let sig = format_params_sig(&m.params, ctx)?;
        let method = ts_prop_name(&to_camel_case(&m.name));
        let _ = writeln!(out, "  async {method}({sig}): Promise<number> {{");
        let args_expr = format_args_expr(&m.params, needs_json_helper);
        let _ = writeln!(
            out,
            "    const _rpcqlPlan = this.#planner.planMod(_RPCQL_MODULE_JSON, {}, {args_expr});",
            ts_string_literal(&m.runtime_name())
        );
        out.push_str("    if (_rpcqlPlan === null) return 0;\n");
        out.push_str(
            "    const [_rpcqlRes] = await this.#db.query(_rpcqlPlan.sql, _rpcqlPlan.params);\n",
        );
        out.push_str(
            "    return Number((_rpcqlRes as { readonly affectedRows: number }).affectedRows);\n  }\n",
        );
    }

    out.push_str("}\n\n");

    if needs_splice {
        out.push_str(concat!(
            "function _rpcqlSpliceTemplate(tpl: unknown, slots: readonly unknown[]): unknown {\n",
            "  if (Array.isArray(tpl)) {\n",
            "    return tpl.map((item) => _rpcqlSpliceTemplate(item, slots));\n",
            "  }\n",
            "  if (typeof tpl === \"object\" && tpl !== null) {\n",
            "    const obj = tpl as Record<string, unknown>;\n",
            "    const keys = Object.keys(obj);\n",
            "    if (keys.length === 1 && keys[0] === \"$rpcql_rel\" && typeof obj[\"$rpcql_rel\"] === \"number\") {\n",
            "      const idx = obj[\"$rpcql_rel\"];\n",
            "      if (idx < 0 || idx >= slots.length) {\n",
            "        throw new Error(\"rpcql: missing materialized result for query slot \" + String(idx));\n",
            "      }\n",
            "      return slots[idx];\n",
            "    }\n",
            "    const out: Record<string, unknown> = {};\n",
            "    for (const key of keys) {\n",
            "      out[key] = _rpcqlSpliceTemplate(obj[key], slots);\n",
            "    }\n",
            "    return out;\n",
            "  }\n",
            "  return tpl;\n",
            "}\n\n",
        ));
    }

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
    needs_splice: &mut bool,
) -> Result<(), String> {
    out.push('\n');
    emit_jsdoc(out, doc, "  ");
    let sig = format_params_sig(params, ctx)?;
    let method = ts_prop_name(&to_camel_case(name));
    let ret_ty = format_ts_type(return_type, ctx)?;
    let _ = writeln!(out, "  async {method}({sig}): Promise<{ret_ty}> {{");
    let args_expr = format_args_expr(params, needs_json_helper);
    let _ = writeln!(
        out,
        "    const _rpcqlPlan = this.#planner.planQueryValue(_RPCQL_MODULE_JSON, {}, {args_expr});",
        ts_string_literal(runtime_name)
    );
    let decode_expr = decoder.decode_expr(return_type, "_rpcqlVal", ctx)?;
    let uses_val = decode_expr.contains("_rpcqlVal");
    let one_err_prefix = ts_string_literal(&format!(
        "rpcql query `{name}`: `one()` expected exactly 1 row, got "
    ));
    if uses_val {
        out.push_str("    const _rpcqlSlots: unknown[] = [];\n");
    }
    out.push_str("    for (const _rpcqlSlot of _rpcqlPlan.queries) {\n");
    out.push_str(
        "      const [_rpcqlRaw] = await this.#db.query(_rpcqlSlot.sql.sql, _rpcqlSlot.sql.params);\n",
    );
    if uses_val {
        out.push_str(
            "      const _rpcqlRows = (_rpcqlRaw as readonly Record<string, unknown>[]).map((_rpcqlRow) => ({ ..._rpcqlRow }));\n",
        );
        out.push_str("      if (_rpcqlSlot.cardinality === \"many\") {\n");
        out.push_str("        _rpcqlSlots.push(_rpcqlRows);\n");
        out.push_str("      } else if (_rpcqlSlot.cardinality === \"optional\") {\n");
        out.push_str("        _rpcqlSlots.push(_rpcqlRows.length > 0 ? _rpcqlRows[0] : null);\n");
        out.push_str("      } else {\n");
        out.push_str("        if (_rpcqlRows.length !== 1) {\n");
        let _ = writeln!(
            out,
            "          throw new Error({one_err_prefix} + String(_rpcqlRows.length));"
        );
        out.push_str("        }\n");
        out.push_str("        _rpcqlSlots.push(_rpcqlRows[0]);\n");
        out.push_str("      }\n");
    } else {
        out.push_str("      const _rpcqlRows = _rpcqlRaw as readonly Record<string, unknown>[];\n");
        out.push_str("      if (_rpcqlSlot.cardinality === \"one\" && _rpcqlRows.length !== 1) {\n");
        let _ = writeln!(
            out,
            "        throw new Error({one_err_prefix} + String(_rpcqlRows.length));"
        );
        out.push_str("      }\n");
    }
    out.push_str("    }\n");
    if uses_val {
        *needs_splice = true;
        out.push_str(
            "    const _rpcqlVal = _rpcqlSpliceTemplate(_rpcqlPlan.template, _rpcqlSlots);\n",
        );
    }
    let _ = writeln!(out, "    return {decode_expr};\n  }}");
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

fn decode_row_field(cname: &str, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let access = format!("_rpcqlRow[{}]", ts_string_literal(cname));
    let nullable = ty.is_maybe();
    let InterfaceType::Scalar { name } = ty.unwrap_maybe() else {
        return access;
    };
    let mapped = ctx.config.ts_mysql_scalar(name);
    match (name.as_str(), mapped, nullable) {
        ("bool", "boolean", false) => format!("Boolean({access})"),
        ("bool", "boolean", true) => format!("{access} === null ? null : Boolean({access})"),
        (_, "number", false) => format!("Number({access})"),
        (_, "number", true) => format!("{access} === null ? null : Number({access})"),
        (_, "bigint", false) => format!("BigInt({access} as number | string)"),
        (_, "bigint", true) => {
            format!("{access} === null ? null : BigInt({access} as number | string)")
        }
        (_, other, false) => format!("{access} as {other}"),
        (_, other, true) => format!("{access} as {other} | null"),
    }
}

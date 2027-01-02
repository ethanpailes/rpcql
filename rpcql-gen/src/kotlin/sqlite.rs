use super::{
    emit_json_parser, emit_kdoc, emit_module_json_val, format_kt_type, format_params_sig,
    kotlin_string_literal, kt_ident, kt_param_ident, row_class_name, to_camel_case,
    KotlinModuleCtx, ValueDecoderCollector, ValueDialect,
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
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Kotlin SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json = match ctx.shared_module_expr {
        Some(_) => None,
        None => Some(ctx.module_json.ok_or_else(|| {
            "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?),
    };

    imports.insert("rpcqlsqlite.Executor".to_string());

    let mut has_rows_method = false;
    let mut has_value_queries = false;
    let mut needs_base64 = false;
    let mut value_decoders = ValueDecoderCollector::new(ValueDialect::Sqlite);

    for q in &ctx.interface.queries {
        if let Some(rt) = &q.return_type {
            has_value_queries = true;
            emit_kdoc(out, q.doc.as_deref(), "    ");
            let sig = format_params_sig(&q.params, ctx, mod_ctx)?;
            let method = kt_ident(&to_camel_case(&q.name));
            let ret_ty = format_kt_type(rt, ctx, mod_ctx)?;
            let decode_expr = value_decoders.decode_root_expr(rt, "_rpcqlVal", ctx, mod_ctx)?;
            let _ = writeln!(out, "    fun {method}({sig}): {ret_ty} {{");
            emit_args_json(out, &q.params, needs_json_writer);
            let _ = writeln!(
                out,
                "        val _rpcqlRaw = executor.queryValueJson(MODULE_JSON, {}, _rpcqlArgs)",
                kotlin_string_literal(&q.runtime_name())
            );
            out.push_str("        val _rpcqlVal = JsonParser(_rpcqlRaw).parseValue()\n");
            let _ = writeln!(out, "        return {decode_expr}");
            out.push_str("    }\n\n");
        } else {
            has_rows_method = true;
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
                mod_ctx,
                needs_json_writer,
                &mut needs_base64,
            )?;
        }
    }

    for m in &ctx.interface.modifications {
        match &m.returns {
            InterfaceModReturn::Count => {
                emit_kdoc(out, m.doc.as_deref(), "    ");
                let sig = format_params_sig(&m.params, ctx, mod_ctx)?;
                let method = kt_ident(&to_camel_case(&m.name));
                let _ = writeln!(out, "    fun {method}({sig}): Long {{");
                emit_args_json(out, &m.params, needs_json_writer);
                let _ = writeln!(
                    out,
                    "        return executor.modCountJson(MODULE_JSON, {}, _rpcqlArgs)",
                    kotlin_string_literal(&m.runtime_name())
                );
                out.push_str("    }\n\n");
            }
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                has_rows_method = true;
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
                    mod_ctx,
                    needs_json_writer,
                    &mut needs_base64,
                )?;
            }
        }
    }

    if let Some(expr) = ctx.shared_module_expr {
        let _ = writeln!(companion, "        val MODULE_JSON: String = {expr}\n");
    } else if let Some(module_json) = module_json {
        // Split MODULE_JSON across buildString appends to stay under the JVM's 65,535-byte
        // CONSTANT_Utf8 literal limit even for large compiled modules.
        emit_module_json_val(companion, module_json, "        ");
        companion.push('\n');
    }

    if has_rows_method || has_value_queries {
        if needs_base64 {
            imports.insert("java.util.Base64".to_string());
        }
        emit_json_parser(companion, needs_base64, has_value_queries);
    }
    if has_value_queries {
        value_decoders.emit(companion, ctx, mod_ctx, imports, needs_json_writer)?;
    }

    Ok("private val executor: Executor")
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
    mod_ctx: KotlinModuleCtx<'_>,
    needs_json_writer: &mut bool,
    needs_base64: &mut bool,
) -> Result<(), String> {
    emit_kdoc(out, doc, "    ");
    let sig = format_params_sig(params, ctx, mod_ctx)?;
    let method = kt_ident(&to_camel_case(name));
    let row_name = row_class_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("List<{row_name}>"),
        RowCardinality::Optional => format!("{row_name}?"),
        RowCardinality::One => row_name.clone(),
    };
    let lead = match cardinality {
        RowCardinality::Many => "return",
        RowCardinality::Optional | RowCardinality::One => "val _rpcqlOut =",
    };
    let _ = writeln!(out, "    fun {method}({sig}): {ret_ty} {{");
    emit_args_json(out, params, needs_json_writer);
    let _ = writeln!(
        out,
        "        val _rpcqlRaw = executor.{exec_method}(MODULE_JSON, {}, _rpcqlArgs)",
        kotlin_string_literal(runtime_name)
    );
    out.push_str("        val _rpcqlParsed = JsonParser(_rpcqlRaw).parseArray()\n");
    if fields.is_empty() {
        let _ = writeln!(out, "        {lead} _rpcqlParsed.map {{ {row_name}() }}");
    } else {
        let _ = writeln!(out, "        {lead} _rpcqlParsed.map {{ _rpcqlItem ->");
        out.push_str("            @Suppress(\"UNCHECKED_CAST\")\n");
        out.push_str("            val _rpcqlRow = _rpcqlItem as Map<String, Any?>\n");
        let _ = writeln!(out, "            {row_name}(");
        let total = fields.len();
        for (idx, (cname, cty)) in fields.iter().enumerate() {
            let expr = decode_row_field(cname, cty, ctx, needs_base64)?;
            let comma = if idx + 1 < total { "," } else { "" };
            let _ = writeln!(out, "                {expr}{comma}");
        }
        out.push_str("            )\n        }\n");
    }
    match cardinality {
        RowCardinality::Many => {}
        RowCardinality::Optional => {
            out.push_str("        return _rpcqlOut.firstOrNull()\n");
        }
        RowCardinality::One => {
            let err_prefix = kotlin_string_literal(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ));
            let _ = writeln!(
                out,
                "        if (_rpcqlOut.size != 1) error({err_prefix} + _rpcqlOut.size)"
            );
            out.push_str("        return _rpcqlOut[0]\n");
        }
    }
    out.push_str("    }\n\n");
    Ok(())
}

fn emit_args_json(out: &mut String, params: &[InterfaceField], needs_json_writer: &mut bool) {
    if params.is_empty() {
        out.push_str("        val _rpcqlArgs = \"[]\"\n");
        return;
    }
    *needs_json_writer = true;
    out.push_str("        val _rpcqlArgs = buildString {\n            append('[')\n");
    for (idx, p) in params.iter().enumerate() {
        if idx > 0 {
            out.push_str("            append(',')\n");
        }
        let pname = kt_param_ident(&to_camel_case(&p.name));
        let _ = writeln!(out, "            writeJsonValue(this, {pname})");
    }
    out.push_str("            append(']')\n        }\n");
}

fn decode_row_field(
    cname: &str,
    ty: &InterfaceType,
    ctx: &GenContext<'_>,
    needs_base64: &mut bool,
) -> Result<String, String> {
    let key = kotlin_string_literal(cname);
    let raw = format!("_rpcqlRow[{key}]");
    let nullable = ty.is_maybe();
    let scalar_name = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return Ok(raw),
    };
    let mapped = ctx.config.kotlin_sqlite_scalar(scalar_name)?;
    let expr = match (scalar_name, mapped, nullable) {
        (_, "Boolean", false) => format!("{raw} as Boolean"),
        (_, "Boolean", true) => format!("{raw} as Boolean?"),
        (_, "Long", false) => format!("({raw} as Number).toLong()"),
        (_, "Long", true) => format!("({raw} as Number?)?.toLong()"),
        (_, "Double", false) => format!("({raw} as Number).toDouble()"),
        (_, "Double", true) => format!("({raw} as Number?)?.toDouble()"),
        ("blob", "ByteArray", false) => {
            *needs_base64 = true;
            format!("Base64.getDecoder().decode({raw} as String)")
        }
        ("blob", "ByteArray", true) => {
            *needs_base64 = true;
            format!("decodeBase64Nullable({raw})")
        }
        (_, "String", false) => format!("{raw} as String"),
        (_, "String", true) => format!("{raw} as String?"),
        (_, other, false) => format!("{raw} as {other}"),
        (_, other, true) => format!("{raw} as {other}?"),
    };
    Ok(expr)
}

use super::{
    Base64Mode, DecodeNeeds, ModuleLayout, emit_build_module_json, emit_javadoc, emit_json_parser,
    emit_value_decoders, format_decode_expr, format_java_type, format_params_sig, java_ident,
    java_param_ident, java_string_literal, row_record_name, to_camel_case,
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
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Java SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json = if ctx.shared_module_expr.is_none() {
        Some(ctx.module_json.ok_or_else(|| {
            "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?)
    } else {
        None
    };

    imports.insert("rpcqlsqlite.Executor".to_string());

    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    let mut has_rows_method = false;
    let mut needs_value_parser = false;
    let mut needs_base64 = false;
    let mut decode_needs = DecodeNeeds::default();

    if let Some(expr) = ctx.shared_module_expr {
        let _ = writeln!(out, "    private static final String MODULE_JSON = {expr};\n");
    } else {
        out.push_str("    private static final String MODULE_JSON = buildModuleJson();\n\n");
    }
    out.push_str("    private final Executor executor;\n\n");
    let _ = writeln!(
        out,
        "    public {client_name}(Executor executor) {{\n        this.executor = Objects.requireNonNull(executor, \"executor\");\n    }}\n"
    );

    for q in &ctx.interface.queries {
        let runtime_name = q.runtime_name();
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                &q.name,
                &runtime_name,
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
        has_rows_method = true;
        emit_rows_method(
            out,
            "queryJson",
            &q.name,
            &runtime_name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
            RowCardinality::Many,
            ctx,
            layout,
            imports,
            needs_json_writer,
            &mut needs_base64,
        )?;
    }

    for m in &ctx.interface.modifications {
        let runtime_name = m.runtime_name();
        match &m.returns {
            InterfaceModReturn::Count => {
                emit_javadoc(out, m.doc.as_deref(), "    ");
                let sig = format_params_sig(&m.params, ctx, layout, imports)?;
                let method = java_ident(&to_camel_case(&m.name));
                let _ = writeln!(out, "    public long {method}({sig}) {{");
                emit_args_json(out, &m.params, needs_json_writer);
                let _ = writeln!(
                    out,
                    "        return executor.modCountJson(MODULE_JSON, {}, _rpcqlArgs);",
                    java_string_literal(&runtime_name)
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
                    &runtime_name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    layout,
                    imports,
                    needs_json_writer,
                    &mut needs_base64,
                )?;
            }
        }
    }

    if let Some(module_json) = module_json {
        emit_build_module_json(out, module_json);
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
    }

    if has_rows_method || needs_value_parser {
        let base64_mode = if needs_base64 || decode_needs.base64 {
            Base64Mode::StringOnly
        } else {
            Base64Mode::None
        };
        emit_json_parser(out, imports, base64_mode, needs_value_parser);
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
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
    needs_value_parser: &mut bool,
    decode_needs: &mut DecodeNeeds,
) -> Result<(), String> {
    emit_javadoc(out, doc, "    ");
    let sig = format_params_sig(params, ctx, layout, imports)?;
    let method = java_ident(&to_camel_case(name));
    let is_unit = matches!(return_type, InterfaceType::Unit);
    let ret_ty = if is_unit {
        "void".to_string()
    } else {
        format_java_type(return_type, false, ctx, layout, imports)?
    };
    let _ = writeln!(out, "    public {ret_ty} {method}({sig}) {{");
    emit_args_json(out, params, needs_json_writer);
    if is_unit {
        let _ = writeln!(
            out,
            "        executor.queryValueJson(MODULE_JSON, {}, _rpcqlArgs);",
            java_string_literal(runtime_name)
        );
    } else {
        *needs_value_parser = true;
        let _ = writeln!(
            out,
            "        String _rpcqlRaw = executor.queryValueJson(MODULE_JSON, {}, _rpcqlArgs);",
            java_string_literal(runtime_name)
        );
        out.push_str("        Object _rpcqlVal = new JsonParser(_rpcqlRaw).parseValue();\n");
        let mut var_counter = 0usize;
        let expr = format_decode_expr(
            return_type,
            "_rpcqlVal",
            false,
            ctx,
            &mut var_counter,
            decode_needs,
        )?;
        let _ = writeln!(out, "        return {expr};");
    }
    out.push_str("    }\n\n");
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
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
    needs_base64: &mut bool,
) -> Result<(), String> {
    imports.insert("java.util.List".to_string());
    imports.insert("java.util.ArrayList".to_string());
    emit_javadoc(out, doc, "    ");
    let sig = format_params_sig(params, ctx, layout, imports)?;
    let method = java_ident(&to_camel_case(name));
    let row_name = row_record_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("List<{row_name}>"),
        RowCardinality::Optional | RowCardinality::One => row_name.clone(),
    };
    let _ = writeln!(out, "    public {ret_ty} {method}({sig}) {{");
    emit_args_json(out, params, needs_json_writer);
    let _ = writeln!(
        out,
        "        String _rpcqlRaw = executor.{exec_method}(MODULE_JSON, {}, _rpcqlArgs);",
        java_string_literal(runtime_name)
    );
    out.push_str("        List<Object> _rpcqlParsed = new JsonParser(_rpcqlRaw).parseArray();\n");
    let _ = writeln!(
        out,
        "        List<{row_name}> _rpcqlOut = new ArrayList<>(_rpcqlParsed.size());"
    );
    out.push_str("        for (Object _rpcqlItem : _rpcqlParsed) {\n");
    if fields.is_empty() {
        let _ = writeln!(out, "            _rpcqlOut.add(new {row_name}());");
    } else {
        out.push_str("            @SuppressWarnings(\"unchecked\")\n");
        out.push_str("            Map<String, Object> _rpcqlRow = (Map<String, Object>) _rpcqlItem;\n");
        let _ = writeln!(out, "            _rpcqlOut.add(new {row_name}(");
        let total = fields.len();
        for (idx, (cname, cty)) in fields.iter().enumerate() {
            let expr = decode_row_field(cname, cty, ctx, needs_base64)?;
            let comma = if idx + 1 < total { "," } else { "" };
            let _ = writeln!(out, "                {expr}{comma}");
        }
        out.push_str("            ));\n");
    }
    out.push_str("        }\n");
    match cardinality {
        RowCardinality::Many => {
            out.push_str("        return _rpcqlOut;\n");
        }
        RowCardinality::Optional => {
            out.push_str("        return _rpcqlOut.isEmpty() ? null : _rpcqlOut.get(0);\n");
        }
        RowCardinality::One => {
            let err_prefix = java_string_literal(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ));
            out.push_str("        if (_rpcqlOut.size() != 1) {\n");
            let _ = writeln!(
                out,
                "            throw new IllegalStateException({err_prefix} + _rpcqlOut.size());"
            );
            out.push_str("        }\n");
            out.push_str("        return _rpcqlOut.get(0);\n");
        }
    }
    out.push_str("    }\n\n");
    Ok(())
}

fn emit_args_json(out: &mut String, params: &[InterfaceField], needs_json_writer: &mut bool) {
    if params.is_empty() {
        out.push_str("        String _rpcqlArgs = \"[]\";\n");
        return;
    }
    *needs_json_writer = true;
    out.push_str("        StringBuilder _rpcqlSb = new StringBuilder();\n        _rpcqlSb.append('[');\n");
    for (idx, p) in params.iter().enumerate() {
        if idx > 0 {
            out.push_str("        _rpcqlSb.append(',');\n");
        }
        let pname = java_param_ident(&to_camel_case(&p.name));
        let _ = writeln!(out, "        writeJsonValue(_rpcqlSb, {pname});");
    }
    out.push_str("        _rpcqlSb.append(']');\n        String _rpcqlArgs = _rpcqlSb.toString();\n");
}

fn decode_row_field(
    cname: &str,
    ty: &InterfaceType,
    ctx: &GenContext<'_>,
    needs_base64: &mut bool,
) -> Result<String, String> {
    let key = java_string_literal(cname);
    let raw = format!("_rpcqlRow.get({key})");
    let nullable = ty.is_maybe();
    let scalar_name = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } => name.as_str(),
        _ => return Ok(format!("(Object) {raw}")),
    };
    let mapped = ctx.config.java_sqlite_scalar(scalar_name)?;
    let expr = match (scalar_name, mapped, nullable) {
        (_, "boolean", false) => format!("((Boolean) {raw}).booleanValue()"),
        (_, "boolean", true) => format!("(Boolean) {raw}"),
        (_, "long", false) => format!("((Number) {raw}).longValue()"),
        (_, "long", true) => format!("({raw} == null ? null : ((Number) {raw}).longValue())"),
        (_, "double", false) => format!("((Number) {raw}).doubleValue()"),
        (_, "double", true) => format!("({raw} == null ? null : ((Number) {raw}).doubleValue())"),
        ("blob", "byte[]", _) => {
            *needs_base64 = true;
            format!("decodeBase64({raw})")
        }
        (_, "String", _) => format!("(String) {raw}"),
        (_, other, _) => format!("({other}) {raw}"),
    };
    Ok(expr)
}

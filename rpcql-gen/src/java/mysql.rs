use super::{
    Base64Mode, DecodeNeeds, ModuleLayout, emit_build_module_json, emit_javadoc, emit_json_parser,
    emit_value_decoders, format_decode_expr, format_java_type, format_params_sig, java_ident,
    java_param_ident, java_string_literal, row_record_name, to_camel_case,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::BTreeSet;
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
            "unsupported Java MySQL driver `{}` (expected `jdbc`)",
            ctx.driver
        ));
    }
    let module_json = if ctx.shared_module_expr.is_none() {
        Some(ctx.module_json.ok_or_else(|| {
            "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?)
    } else {
        None
    };
    for m in &ctx.interface.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            return Err(format!(
                "modify `{}` uses `.returning(...)`, but MySQL does not support INSERT/UPDATE ... RETURNING",
                m.name
            ));
        }
    }

    let has_ops = !ctx.interface.queries.is_empty() || !ctx.interface.modifications.is_empty();
    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    let has_plain_ops = ctx.interface.queries.iter().any(|q| q.return_type.is_none())
        || !ctx.interface.modifications.is_empty();
    *needs_json_writer = true;
    imports.insert("java.sql.Connection".to_string());
    imports.insert("java.sql.ResultSet".to_string());
    imports.insert("java.sql.SQLException".to_string());
    imports.insert("java.sql.Statement".to_string());
    imports.insert("rpcqlmysql.Planner".to_string());
    if has_ops {
        imports.insert("java.sql.PreparedStatement".to_string());
        imports.insert("java.sql.Types".to_string());
        imports.insert("java.util.List".to_string());
    }
    if has_plain_ops {
        imports.insert("rpcqlmysql.PlannedSql".to_string());
    }
    let mut decode_needs = DecodeNeeds::default();

    if let Some(expr) = ctx.shared_module_expr {
        let _ = writeln!(out, "    private static final String MODULE_JSON = {expr};\n");
    } else {
        out.push_str("    private static final String MODULE_JSON = buildModuleJson();\n\n");
    }
    out.push_str("    private final Connection conn;\n\n");
    let _ = writeln!(
        out,
        "    public {client_name}(Connection conn) {{\n        this.conn = Objects.requireNonNull(conn, \"conn\");\n    }}\n"
    );

    out.push_str(concat!(
        "    /** Verifies the module's referenced schema against the live MySQL database. */\n",
        "    public void verifySchema() throws SQLException {\n",
        "        StringBuilder sb = new StringBuilder(\"[\");\n",
        "        try (Statement st = conn.createStatement();\n",
        "             ResultSet rs = st.executeQuery(Planner.introspectSql())) {\n",
        "            boolean first = true;\n",
        "            while (rs.next()) {\n",
        "                if (!first) sb.append(',');\n",
        "                first = false;\n",
        "                sb.append(\"{\\\"table\\\":\");\n",
        "                writeJsonString(sb, rs.getString(1));\n",
        "                sb.append(\",\\\"column\\\":\");\n",
        "                writeJsonString(sb, rs.getString(2));\n",
        "                sb.append(\",\\\"data_type\\\":\");\n",
        "                writeJsonString(sb, rs.getString(3));\n",
        "                sb.append(\",\\\"column_type\\\":\");\n",
        "                writeJsonString(sb, rs.getString(4));\n",
        "                sb.append(\",\\\"not_null\\\":\").append(rs.getBoolean(5)).append('}');\n",
        "            }\n",
        "        }\n",
        "        sb.append(']');\n",
        "        Planner.verifySchema(MODULE_JSON, sb.toString());\n",
        "    }\n\n",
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
                layout,
                imports,
                &mut decode_needs,
            )?;
            continue;
        }
        imports.insert("java.util.ArrayList".to_string());
        imports.insert("java.util.List".to_string());
        emit_javadoc(out, q.doc.as_deref(), "    ");
        let sig = format_params_sig(&q.params, ctx, layout, imports)?;
        let method = java_ident(&to_camel_case(&q.name));
        let row_name = row_record_name(&q.name);
        let _ = writeln!(
            out,
            "    public List<{row_name}> {method}({sig}) throws SQLException {{"
        );
        emit_args_json(out, &q.params);
        let _ = writeln!(
            out,
            "        PlannedSql _rpcqlPlan = Planner.planQuery(MODULE_JSON, {}, _rpcqlArgs);",
            java_string_literal(&q.runtime_name())
        );
        let _ = writeln!(out, "        List<{row_name}> _rpcqlOut = new ArrayList<>();");
        out.push_str(
            "        try (PreparedStatement _rpcqlPs = conn.prepareStatement(_rpcqlPlan.sql())) {\n",
        );
        out.push_str("            bindParams(_rpcqlPs, _rpcqlPlan.params());\n");
        out.push_str("            try (ResultSet _rpcqlRs = _rpcqlPs.executeQuery()) {\n");
        out.push_str("                while (_rpcqlRs.next()) {\n");
        if q.returns.fields.is_empty() {
            let _ = writeln!(out, "                    _rpcqlOut.add(new {row_name}());");
        } else {
            let _ = writeln!(out, "                    _rpcqlOut.add(new {row_name}(");
            let total = q.returns.fields.len();
            for (idx, (_cname, cty)) in q.returns.fields.iter().enumerate() {
                let expr = decode_row_col(idx + 1, cty, ctx);
                let comma = if idx + 1 < total { "," } else { "" };
                let _ = writeln!(out, "                        {expr}{comma}");
            }
            out.push_str("                    ));\n");
        }
        out.push_str("                }\n            }\n        }\n        return _rpcqlOut;\n    }\n\n");
    }

    for m in &ctx.interface.modifications {
        emit_javadoc(out, m.doc.as_deref(), "    ");
        let sig = format_params_sig(&m.params, ctx, layout, imports)?;
        let method = java_ident(&to_camel_case(&m.name));
        let _ = writeln!(out, "    public long {method}({sig}) throws SQLException {{");
        emit_args_json(out, &m.params);
        let _ = writeln!(
            out,
            "        PlannedSql _rpcqlPlan = Planner.planMod(MODULE_JSON, {}, _rpcqlArgs);",
            java_string_literal(&m.runtime_name())
        );
        out.push_str("        if (_rpcqlPlan == null) {\n            return 0L;\n        }\n");
        out.push_str(
            "        try (PreparedStatement _rpcqlPs = conn.prepareStatement(_rpcqlPlan.sql())) {\n",
        );
        out.push_str("            bindParams(_rpcqlPs, _rpcqlPlan.params());\n");
        out.push_str("            return (long) _rpcqlPs.executeUpdate();\n        }\n    }\n\n");
    }

    if has_ops {
        out.push_str(concat!(
            "    private static void bindParams(PreparedStatement ps, List<Object> params) throws SQLException {\n",
            "        for (int i = 0; i < params.size(); i++) {\n",
            "            int pos = i + 1;\n",
            "            Object value = params.get(i);\n",
            "            if (value == null) {\n",
            "                ps.setNull(pos, Types.NULL);\n",
            "            } else if (value instanceof Boolean b) {\n",
            "                ps.setBoolean(pos, b);\n",
            "            } else if (value instanceof Long l) {\n",
            "                ps.setLong(pos, l);\n",
            "            } else if (value instanceof Integer n) {\n",
            "                ps.setInt(pos, n);\n",
            "            } else if (value instanceof Double d) {\n",
            "                ps.setDouble(pos, d);\n",
            "            } else if (value instanceof byte[] bytes) {\n",
            "                ps.setBytes(pos, bytes);\n",
            "            } else if (value instanceof String s) {\n",
            "                ps.setString(pos, s);\n",
            "            } else {\n",
            "                ps.setObject(pos, value);\n",
            "            }\n",
            "        }\n",
            "    }\n\n",
        ));
    }

    if has_value_queries {
        imports.insert("java.sql.ResultSetMetaData".to_string());
        imports.insert("java.util.ArrayList".to_string());
        imports.insert("java.util.Base64".to_string());
        imports.insert("java.util.LinkedHashMap".to_string());
        imports.insert("java.util.List".to_string());
        imports.insert("java.util.Map".to_string());
        emit_value_plan_helpers(out);
        emit_value_decoders(
            out,
            ctx,
            layout,
            imports,
            needs_json_writer,
            &mut decode_needs,
        )?;
        let base64_mode = if decode_needs.base64 {
            Base64Mode::StringOrBytes
        } else {
            Base64Mode::None
        };
        emit_json_parser(out, imports, base64_mode, true);
    }

    if let Some(module_json) = module_json {
        emit_build_module_json(out, module_json);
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
    let _ = writeln!(
        out,
        "    public {ret_ty} {method}({sig}) throws SQLException {{"
    );
    emit_args_json(out, params);
    let _ = writeln!(
        out,
        "        String _rpcqlPlanRaw = Planner.planQueryValueJson(MODULE_JSON, {}, _rpcqlArgs);",
        java_string_literal(runtime_name)
    );
    if is_unit {
        let _ = writeln!(
            out,
            "        executeValuePlan({}, _rpcqlPlanRaw);",
            java_string_literal(name)
        );
    } else {
        let _ = writeln!(
            out,
            "        Object _rpcqlVal = executeValuePlan({}, _rpcqlPlanRaw);",
            java_string_literal(name)
        );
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

fn emit_value_plan_helpers(out: &mut String) {
    out.push_str(concat!(
        "    @SuppressWarnings(\"unchecked\")\n",
        "    private Object executeValuePlan(String queryName, String planRaw) throws SQLException {\n",
        "        Map<String, Object> plan = (Map<String, Object>) new JsonParser(planRaw).parseValue();\n",
        "        List<Object> queries = (List<Object>) plan.get(\"queries\");\n",
        "        List<Object> slots = new ArrayList<>(queries.size());\n",
        "        for (Object qObj : queries) {\n",
        "            Map<String, Object> slot = (Map<String, Object>) qObj;\n",
        "            Map<String, Object> sqlObj = (Map<String, Object>) slot.get(\"sql\");\n",
        "            String sql = (String) sqlObj.get(\"sql\");\n",
        "            List<Object> rawParams = (List<Object>) sqlObj.get(\"params\");\n",
        "            List<Object> params = decodePlanParams(rawParams);\n",
        "            String cardinality = (String) slot.get(\"cardinality\");\n",
        "            List<Object> rows = new ArrayList<>();\n",
        "            try (PreparedStatement ps = conn.prepareStatement(sql)) {\n",
        "                bindParams(ps, params);\n",
        "                try (ResultSet rs = ps.executeQuery()) {\n",
        "                    ResultSetMetaData meta = rs.getMetaData();\n",
        "                    int colCount = meta.getColumnCount();\n",
        "                    while (rs.next()) {\n",
        "                        Map<String, Object> row = new LinkedHashMap<>(colCount);\n",
        "                        for (int c = 1; c <= colCount; c++) {\n",
        "                            Object val = rs.getObject(c);\n",
        "                            if (val instanceof String s && \"JSON\".equalsIgnoreCase(meta.getColumnTypeName(c))) {\n",
        "                                val = new JsonParser(s).parseValue();\n",
        "                            }\n",
        "                            row.put(meta.getColumnLabel(c), val);\n",
        "                        }\n",
        "                        rows.add(row);\n",
        "                    }\n",
        "                }\n",
        "            }\n",
        "            switch (cardinality) {\n",
        "                case \"many\" -> slots.add(rows);\n",
        "                case \"optional\" -> slots.add(rows.isEmpty() ? null : rows.get(0));\n",
        "                case \"one\" -> {\n",
        "                    if (rows.size() != 1) {\n",
        "                        throw new SQLException(\"query `\" + queryName + \"`: `one()` expected exactly 1 row, got \" + rows.size());\n",
        "                    }\n",
        "                    slots.add(rows.get(0));\n",
        "                }\n",
        "                default -> throw new SQLException(\"query `\" + queryName + \"`: unknown cardinality `\" + cardinality + \"`\");\n",
        "            }\n",
        "        }\n",
        "        return spliceTemplate(plan.get(\"template\"), slots);\n",
        "    }\n\n",
        "    @SuppressWarnings(\"unchecked\")\n",
        "    private static List<Object> decodePlanParams(List<Object> rawParams) {\n",
        "        List<Object> params = new ArrayList<>(rawParams.size());\n",
        "        for (Object item : rawParams) {\n",
        "            Map<String, Object> param = (Map<String, Object>) item;\n",
        "            String kind = (String) param.get(\"kind\");\n",
        "            switch (kind) {\n",
        "                case \"null\" -> params.add(null);\n",
        "                case \"blob\" -> params.add(Base64.getDecoder().decode((String) param.get(\"value\")));\n",
        "                case \"int\" -> params.add(((Number) param.get(\"value\")).longValue());\n",
        "                case \"float8\" -> params.add(((Number) param.get(\"value\")).doubleValue());\n",
        "                default -> params.add(param.get(\"value\"));\n",
        "            }\n",
        "        }\n",
        "        return params;\n",
        "    }\n\n",
        "    @SuppressWarnings(\"unchecked\")\n",
        "    private static Object spliceTemplate(Object tpl, List<Object> slots) {\n",
        "        if (tpl instanceof Map<?, ?> rawMap) {\n",
        "            Map<String, Object> map = (Map<String, Object>) rawMap;\n",
        "            if (map.size() == 1 && map.get(\"$rpcql_rel\") instanceof Number n) {\n",
        "                return slots.get(n.intValue());\n",
        "            }\n",
        "            Map<String, Object> out = new LinkedHashMap<>(map.size());\n",
        "            for (Map.Entry<String, Object> entry : map.entrySet()) {\n",
        "                out.put(entry.getKey(), spliceTemplate(entry.getValue(), slots));\n",
        "            }\n",
        "            return out;\n",
        "        }\n",
        "        if (tpl instanceof List<?> list) {\n",
        "            List<Object> out = new ArrayList<>(list.size());\n",
        "            for (Object item : list) {\n",
        "                out.add(spliceTemplate(item, slots));\n",
        "            }\n",
        "            return out;\n",
        "        }\n",
        "        return tpl;\n",
        "    }\n\n",
    ));
}

fn emit_args_json(out: &mut String, params: &[InterfaceField]) {
    if params.is_empty() {
        out.push_str("        String _rpcqlArgs = \"[]\";\n");
        return;
    }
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

fn decode_row_col(col: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let nullable = ty.is_maybe();
    let InterfaceType::Scalar { name } = ty.unwrap_maybe() else {
        return format!("_rpcqlRs.getObject({col})");
    };
    let mapped = ctx.config.java_mysql_scalar(&ctx.interface.dialect, name);
    match (mapped, nullable) {
        ("boolean", false) => format!("_rpcqlRs.getBoolean({col})"),
        ("boolean", true) => {
            format!("(_rpcqlRs.getObject({col}) == null ? null : _rpcqlRs.getBoolean({col}))")
        }
        ("long", false) => format!("_rpcqlRs.getLong({col})"),
        ("long", true) => format!(
            "(_rpcqlRs.getObject({col}) == null ? null : ((Number) _rpcqlRs.getObject({col})).longValue())"
        ),
        ("double", false) => format!("_rpcqlRs.getDouble({col})"),
        ("double", true) => format!(
            "(_rpcqlRs.getObject({col}) == null ? null : ((Number) _rpcqlRs.getObject({col})).doubleValue())"
        ),
        ("byte[]", _) => format!("_rpcqlRs.getBytes({col})"),
        ("String", _) => format!("_rpcqlRs.getString({col})"),
        (other, _) => format!("_rpcqlRs.getObject({col}, {other}.class)"),
    }
}

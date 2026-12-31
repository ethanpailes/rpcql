use super::{
    ModuleLayout, emit_build_module_json, emit_javadoc, format_params_sig, java_ident,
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
        imports.insert("rpcqlmysql.PlannedSql".to_string());
    }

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

    if let Some(module_json) = module_json {
        emit_build_module_json(out, module_json);
    }

    Ok(())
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
    let mapped = ctx.config.java_mysql_scalar(name);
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

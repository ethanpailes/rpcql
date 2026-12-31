use super::{
    emit_kdoc, format_params_sig, kotlin_string_literal, kt_ident, kt_param_ident, row_class_name,
    to_camel_case,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::BTreeSet;
use std::fmt::Write;

const MODULE_JSON_CHUNK_CHARS: usize = 8192;

pub(super) fn emit_client(
    out: &mut String,
    companion: &mut String,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<&'static str, String> {
    if ctx.driver != "jdbc" {
        return Err(format!(
            "unsupported Kotlin MySQL driver `{}` (expected `jdbc`)",
            ctx.driver
        ));
    }
    let module_json = ctx.module_json.ok_or_else(|| {
        "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
            .to_string()
    })?;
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
    imports.insert("rpcqlmysql.Planner".to_string());
    if has_ops {
        imports.insert("java.sql.PreparedStatement".to_string());
        imports.insert("java.sql.Types".to_string());
    }

    out.push_str(concat!(
        "    /** Verifies the module's referenced schema against the live MySQL database. */\n",
        "    fun verifySchema() {\n",
        "        val sb = StringBuilder(\"[\")\n",
        "        conn.createStatement().use { st ->\n",
        "            st.executeQuery(Planner.introspectSql()).use { rs ->\n",
        "                var first = true\n",
        "                while (rs.next()) {\n",
        "                    if (!first) sb.append(',')\n",
        "                    first = false\n",
        "                    sb.append(\"{\\\"table\\\":\"); writeJsonString(sb, rs.getString(1))\n",
        "                    sb.append(\",\\\"column\\\":\"); writeJsonString(sb, rs.getString(2))\n",
        "                    sb.append(\",\\\"data_type\\\":\"); writeJsonString(sb, rs.getString(3))\n",
        "                    sb.append(\",\\\"column_type\\\":\"); writeJsonString(sb, rs.getString(4))\n",
        "                    sb.append(\",\\\"not_null\\\":\").append(rs.getBoolean(5)).append('}')\n",
        "                }\n",
        "            }\n",
        "        }\n",
        "        sb.append(']')\n",
        "        Planner.verifySchema(MODULE_JSON, sb.toString())\n",
        "    }\n\n",
    ));

    for q in &ctx.interface.queries {
        emit_kdoc(out, q.doc.as_deref(), "    ");
        let sig = format_params_sig(&q.params, ctx)?;
        let method = kt_ident(&to_camel_case(&q.name));
        let row_name = row_class_name(&q.name);
        let _ = writeln!(out, "    fun {method}({sig}): List<{row_name}> {{");
        emit_args_json(out, &q.params);
        let _ = writeln!(
            out,
            "        val _rpcqlPlan = Planner.planQuery(MODULE_JSON, {}, _rpcqlArgs)",
            kotlin_string_literal(&q.name)
        );
        let _ = writeln!(out, "        val _rpcqlOut = ArrayList<{row_name}>()");
        out.push_str("        conn.prepareStatement(_rpcqlPlan.sql()).use { _rpcqlPs ->\n");
        out.push_str("            bindParams(_rpcqlPs, _rpcqlPlan.params())\n");
        out.push_str("            _rpcqlPs.executeQuery().use { _rpcqlRs ->\n");
        out.push_str("                while (_rpcqlRs.next()) {\n");
        if q.returns.fields.is_empty() {
            let _ = writeln!(out, "                    _rpcqlOut.add({row_name}())");
        } else {
            let _ = writeln!(out, "                    _rpcqlOut.add({row_name}(");
            let total = q.returns.fields.len();
            for (idx, (_cname, cty)) in q.returns.fields.iter().enumerate() {
                let expr = decode_row_col(idx + 1, cty, ctx);
                let comma = if idx + 1 < total { "," } else { "" };
                let _ = writeln!(out, "                        {expr}{comma}");
            }
            out.push_str("                    ))\n");
        }
        out.push_str("                }\n            }\n        }\n        return _rpcqlOut\n    }\n\n");
    }

    for m in &ctx.interface.modifications {
        emit_kdoc(out, m.doc.as_deref(), "    ");
        let sig = format_params_sig(&m.params, ctx)?;
        let method = kt_ident(&to_camel_case(&m.name));
        let _ = writeln!(out, "    fun {method}({sig}): Long {{");
        emit_args_json(out, &m.params);
        let _ = writeln!(
            out,
            "        val _rpcqlPlan = Planner.planMod(MODULE_JSON, {}, _rpcqlArgs) ?: return 0L",
            kotlin_string_literal(&m.name)
        );
        out.push_str("        return conn.prepareStatement(_rpcqlPlan.sql()).use { _rpcqlPs ->\n");
        out.push_str("            bindParams(_rpcqlPs, _rpcqlPlan.params())\n");
        out.push_str("            _rpcqlPs.executeUpdate().toLong()\n        }\n    }\n\n");
    }

    let _ = writeln!(
        companion,
        "        val MODULE_JSON: String = buildString({}) {{",
        module_json.len()
    );
    let mut start = 0usize;
    let mut count = 0usize;
    for (byte_idx, _) in module_json.char_indices() {
        if count == MODULE_JSON_CHUNK_CHARS {
            let chunk = &module_json[start..byte_idx];
            let _ = writeln!(
                companion,
                "            append({})",
                kotlin_string_literal(chunk)
            );
            start = byte_idx;
            count = 0;
        }
        count += 1;
    }
    if start < module_json.len() || module_json.is_empty() {
        let _ = writeln!(
            companion,
            "            append({})",
            kotlin_string_literal(&module_json[start..])
        );
    }
    companion.push_str("        }\n\n");

    if has_ops {
        companion.push_str(concat!(
            "        fun bindParams(ps: PreparedStatement, params: List<Any?>) {\n",
            "            for (i in params.indices) {\n",
            "                val pos = i + 1\n",
            "                when (val value = params[i]) {\n",
            "                    null -> ps.setNull(pos, Types.NULL)\n",
            "                    is Boolean -> ps.setBoolean(pos, value)\n",
            "                    is Long -> ps.setLong(pos, value)\n",
            "                    is Int -> ps.setInt(pos, value)\n",
            "                    is Double -> ps.setDouble(pos, value)\n",
            "                    is ByteArray -> ps.setBytes(pos, value)\n",
            "                    is String -> ps.setString(pos, value)\n",
            "                    else -> ps.setObject(pos, value)\n",
            "                }\n",
            "            }\n",
            "        }\n\n",
        ));
    }

    Ok("private val conn: Connection")
}

fn emit_args_json(out: &mut String, params: &[InterfaceField]) {
    if params.is_empty() {
        out.push_str("        val _rpcqlArgs = \"[]\"\n");
        return;
    }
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

fn decode_row_col(col: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let nullable = ty.is_maybe();
    let InterfaceType::Scalar { name } = ty.unwrap_maybe() else {
        return format!("_rpcqlRs.getObject({col})");
    };
    let mapped = ctx.config.kotlin_mysql_scalar(name);
    match (mapped, nullable) {
        ("Boolean", false) => format!("_rpcqlRs.getBoolean({col})"),
        ("Boolean", true) => {
            format!("if (_rpcqlRs.getObject({col}) == null) null else _rpcqlRs.getBoolean({col})")
        }
        ("Long", false) => format!("_rpcqlRs.getLong({col})"),
        ("Long", true) => format!("(_rpcqlRs.getObject({col}) as? Number)?.toLong()"),
        ("Double", false) => format!("_rpcqlRs.getDouble({col})"),
        ("Double", true) => format!("(_rpcqlRs.getObject({col}) as? Number)?.toDouble()"),
        ("ByteArray", false) => format!("_rpcqlRs.getBytes({col})!!"),
        ("ByteArray", true) => format!("_rpcqlRs.getBytes({col})"),
        ("String", false) => format!("_rpcqlRs.getString({col})!!"),
        ("String", true) => format!("_rpcqlRs.getString({col})"),
        (other, false) => format!("_rpcqlRs.getObject({col}, {other}::class.java)!!"),
        (other, true) => format!("_rpcqlRs.getObject({col}, {other}::class.java)"),
    }
}

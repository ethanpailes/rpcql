use super::{
    emit_json_parser, emit_kdoc, emit_module_json_val, format_kt_type, format_params_sig,
    kotlin_string_literal, kt_ident, kt_param_ident, row_class_name, to_camel_case,
    KotlinModuleCtx, ValueDecoderCollector, ValueDialect,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::BTreeSet;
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
            "unsupported Kotlin MySQL driver `{}` (expected `jdbc`)",
            ctx.driver
        ));
    }
    let module_json = match ctx.shared_module_expr {
        Some(_) => None,
        None => Some(ctx.module_json.ok_or_else(|| {
            "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?),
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
    let mut value_decoders = ValueDecoderCollector::new(ValueDialect::Mysql);
    *needs_json_writer = true;
    imports.insert("java.sql.Connection".to_string());
    imports.insert("rpcqlmysql.Planner".to_string());
    if has_ops {
        imports.insert("java.sql.PreparedStatement".to_string());
        imports.insert("java.sql.Types".to_string());
    }
    if has_value_queries {
        imports.insert("java.sql.ResultSet".to_string());
        imports.insert("java.sql.SQLException".to_string());
        imports.insert("java.util.Base64".to_string());
        value_decoders.needs.as_list = true;
        value_decoders.needs.as_map = true;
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
        if let Some(rt) = &q.return_type {
            emit_kdoc(out, q.doc.as_deref(), "    ");
            let sig = format_params_sig(&q.params, ctx, mod_ctx)?;
            let method = kt_ident(&to_camel_case(&q.name));
            let ret_ty = format_kt_type(rt, ctx, mod_ctx)?;
            let decode_expr = value_decoders.decode_root_expr(rt, "_rpcqlVal", ctx, mod_ctx)?;
            let _ = writeln!(out, "    fun {method}({sig}): {ret_ty} {{");
            emit_args_json(out, &q.params);
            let _ = writeln!(
                out,
                "        val _rpcqlPlanRaw = Planner.planQueryValueJson(MODULE_JSON, {}, _rpcqlArgs)",
                kotlin_string_literal(&q.runtime_name())
            );
            let _ = writeln!(
                out,
                "        val _rpcqlVal = _rpcqlExecValuePlan(conn, {}, _rpcqlPlanRaw)",
                kotlin_string_literal(&q.name)
            );
            let _ = writeln!(out, "        return {decode_expr}");
            out.push_str("    }\n\n");
            continue;
        }
        emit_kdoc(out, q.doc.as_deref(), "    ");
        let sig = format_params_sig(&q.params, ctx, mod_ctx)?;
        let method = kt_ident(&to_camel_case(&q.name));
        let row_name = row_class_name(&q.name);
        let _ = writeln!(out, "    fun {method}({sig}): List<{row_name}> {{");
        emit_args_json(out, &q.params);
        let _ = writeln!(
            out,
            "        val _rpcqlPlan = Planner.planQuery(MODULE_JSON, {}, _rpcqlArgs)",
            kotlin_string_literal(&q.runtime_name())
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
        let sig = format_params_sig(&m.params, ctx, mod_ctx)?;
        let method = kt_ident(&to_camel_case(&m.name));
        let _ = writeln!(out, "    fun {method}({sig}): Long {{");
        emit_args_json(out, &m.params);
        let _ = writeln!(
            out,
            "        val _rpcqlPlan = Planner.planMod(MODULE_JSON, {}, _rpcqlArgs) ?: return 0L",
            kotlin_string_literal(&m.runtime_name())
        );
        out.push_str("        return conn.prepareStatement(_rpcqlPlan.sql()).use { _rpcqlPs ->\n");
        out.push_str("            bindParams(_rpcqlPs, _rpcqlPlan.params())\n");
        out.push_str("            _rpcqlPs.executeUpdate().toLong()\n        }\n    }\n\n");
    }

    if let Some(expr) = ctx.shared_module_expr {
        let _ = writeln!(companion, "        val MODULE_JSON: String = {expr}\n");
    } else if let Some(module_json) = module_json {
        emit_module_json_val(companion, module_json, "        ");
        companion.push('\n');
    }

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

    if has_value_queries {
        emit_json_parser(companion, false, true);
        value_decoders.emit(companion, ctx, mod_ctx, imports, needs_json_writer)?;
        companion.push_str(concat!(
            "        fun _rpcqlDecodePlanParams(rawParams: List<Any?>): List<Any?> {\n",
            "            val out = ArrayList<Any?>(rawParams.size)\n",
            "            for (item in rawParams) {\n",
            "                val param = _rpcqlAsMap(item)\n",
            "                when (param[\"kind\"] as String) {\n",
            "                    \"null\" -> out.add(null)\n",
            "                    \"blob\" -> out.add(Base64.getDecoder().decode(param[\"value\"] as String))\n",
            "                    \"int\" -> out.add((param[\"value\"] as Number).toLong())\n",
            "                    \"float8\" -> out.add((param[\"value\"] as Number).toDouble())\n",
            "                    else -> out.add(param[\"value\"])\n",
            "                }\n",
            "            }\n",
            "            return out\n",
            "        }\n\n",
            "        fun _rpcqlReadRowMap(rs: ResultSet): Map<String, Any?> {\n",
            "            val meta = rs.metaData\n",
            "            val count = meta.columnCount\n",
            "            val row = LinkedHashMap<String, Any?>(count)\n",
            "            for (c in 1..count) {\n",
            "                val label = meta.getColumnLabel(c)\n",
            "                val raw = rs.getObject(c)\n",
            "                if (raw == null) {\n",
            "                    row[label] = null\n",
            "                    continue\n",
            "                }\n",
            "                val typeName = meta.getColumnTypeName(c)\n",
            "                val sqlType = meta.getColumnType(c)\n",
            "                row[label] = when {\n",
            "                    typeName.equals(\"JSON\", ignoreCase = true) && raw is String -> JsonParser(raw).parseValue()\n",
            "                    sqlType == Types.DECIMAL || sqlType == Types.NUMERIC -> rs.getString(c)\n",
            "                    raw is ByteArray -> raw\n",
            "                    raw is Boolean -> raw\n",
            "                    raw is Number -> raw\n",
            "                    raw is String -> raw\n",
            "                    else -> rs.getString(c)\n",
            "                }\n",
            "            }\n",
            "            return row\n",
            "        }\n\n",
            "        fun _rpcqlSpliceTemplate(tpl: Any?, slots: List<Any?>): Any? {\n",
            "            if (tpl is Map<*, *>) {\n",
            "                if (tpl.size == 1 && tpl.containsKey(\"\\$rpcql_rel\")) {\n",
            "                    val idx = (tpl[\"\\$rpcql_rel\"] as Number).toInt()\n",
            "                    return slots[idx]\n",
            "                }\n",
            "                val out = LinkedHashMap<String, Any?>(tpl.size)\n",
            "                for ((k, v) in tpl) {\n",
            "                    out[k as String] = _rpcqlSpliceTemplate(v, slots)\n",
            "                }\n",
            "                return out\n",
            "            }\n",
            "            if (tpl is List<*>) {\n",
            "                return tpl.map { _rpcqlSpliceTemplate(it, slots) }\n",
            "            }\n",
            "            return tpl\n",
            "        }\n\n",
            "        fun _rpcqlExecValuePlan(conn: Connection, queryName: String, planRaw: String): Any? {\n",
            "            val plan = _rpcqlAsMap(JsonParser(planRaw).parseValue())\n",
            "            val queries = _rpcqlAsList(plan[\"queries\"])\n",
            "            val slots = ArrayList<Any?>(queries.size)\n",
            "            for (qItem in queries) {\n",
            "                val qObj = _rpcqlAsMap(qItem)\n",
            "                val sqlObj = _rpcqlAsMap(qObj[\"sql\"])\n",
            "                val sql = sqlObj[\"sql\"] as String\n",
            "                val params = _rpcqlDecodePlanParams(_rpcqlAsList(sqlObj[\"params\"]))\n",
            "                val cardinality = qObj[\"cardinality\"] as String\n",
            "                val rows = ArrayList<Map<String, Any?>>()\n",
            "                conn.prepareStatement(sql).use { ps ->\n",
            "                    bindParams(ps, params)\n",
            "                    ps.executeQuery().use { rs ->\n",
            "                        while (rs.next()) {\n",
            "                            rows.add(_rpcqlReadRowMap(rs))\n",
            "                        }\n",
            "                    }\n",
            "                }\n",
            "                val slotVal: Any? = when (cardinality) {\n",
            "                    \"many\" -> rows\n",
            "                    \"optional\" -> rows.firstOrNull()\n",
            "                    \"one\" -> {\n",
            "                        if (rows.size != 1) {\n",
            "                            throw SQLException(\"rpcql query `$queryName`: `one()` expected exactly 1 row, got ${rows.size}\")\n",
            "                        }\n",
            "                        rows[0]\n",
            "                    }\n",
            "                    else -> throw SQLException(\"rpcql query `$queryName`: unknown cardinality `$cardinality`\")\n",
            "                }\n",
            "                slots.add(slotVal)\n",
            "            }\n",
            "            return _rpcqlSpliceTemplate(plan[\"template\"], slots)\n",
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
    let mapped = ctx.config.kotlin_mysql_scalar(&ctx.interface.dialect, name);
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

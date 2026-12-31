use super::{
    emit_kdoc, format_params_sig, kotlin_string_literal, kt_ident, kt_param_ident, row_class_name,
    to_camel_case,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const MODULE_JSON_CHUNK_CHARS: usize = 8192;

pub(super) fn emit_client(
    out: &mut String,
    companion: &mut String,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<&'static str, String> {
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Kotlin SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json = ctx.module_json.ok_or_else(|| {
        "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
            .to_string()
    })?;

    imports.insert("rpcqlsqlite.Executor".to_string());

    let mut has_rows_method = false;
    let mut needs_base64 = false;

    for q in &ctx.interface.queries {
        has_rows_method = true;
        emit_rows_method(
            out,
            "queryJson",
            &q.name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
            ctx,
            needs_json_writer,
            &mut needs_base64,
        )?;
    }

    for m in &ctx.interface.modifications {
        match &m.returns {
            InterfaceModReturn::Count => {
                emit_kdoc(out, m.doc.as_deref(), "    ");
                let sig = format_params_sig(&m.params, ctx)?;
                let method = kt_ident(&to_camel_case(&m.name));
                let _ = writeln!(out, "    fun {method}({sig}): Long {{");
                emit_args_json(out, &m.params, needs_json_writer);
                let _ = writeln!(
                    out,
                    "        return executor.modCountJson(MODULE_JSON, {}, _rpcqlArgs)",
                    kotlin_string_literal(&m.name)
                );
                out.push_str("    }\n\n");
            }
            InterfaceModReturn::Rows { fields } => {
                has_rows_method = true;
                emit_rows_method(
                    out,
                    "modRowsJson",
                    &m.name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    ctx,
                    needs_json_writer,
                    &mut needs_base64,
                )?;
            }
        }
    }

    // Split MODULE_JSON across buildString appends to stay under the JVM's 65,535-byte
    // CONSTANT_Utf8 literal limit even for large compiled modules.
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

    if has_rows_method {
        if needs_base64 {
            imports.insert("java.util.Base64".to_string());
        }
        emit_json_parser(companion, needs_base64);
    }

    Ok("private val executor: Executor")
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    exec_method: &str,
    name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    ctx: &GenContext<'_>,
    needs_json_writer: &mut bool,
    needs_base64: &mut bool,
) -> Result<(), String> {
    emit_kdoc(out, doc, "    ");
    let sig = format_params_sig(params, ctx)?;
    let method = kt_ident(&to_camel_case(name));
    let row_name = row_class_name(name);
    let _ = writeln!(out, "    fun {method}({sig}): List<{row_name}> {{");
    emit_args_json(out, params, needs_json_writer);
    let _ = writeln!(
        out,
        "        val _rpcqlRaw = executor.{exec_method}(MODULE_JSON, {}, _rpcqlArgs)",
        kotlin_string_literal(name)
    );
    out.push_str("        val _rpcqlParsed = JsonParser(_rpcqlRaw).parseArray()\n");
    if fields.is_empty() {
        let _ = writeln!(out, "        return _rpcqlParsed.map {{ {row_name}() }}");
    } else {
        out.push_str("        return _rpcqlParsed.map { _rpcqlItem ->\n");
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

fn emit_json_parser(out: &mut String, needs_base64: bool) {
    if needs_base64 {
        out.push_str(concat!(
            "        fun decodeBase64Nullable(value: Any?): ByteArray? {\n",
            "            if (value == null) return null\n",
            "            return Base64.getDecoder().decode(value as String)\n",
            "        }\n\n",
        ));
    }
    out.push_str(concat!(
        "        class JsonParser(private val input: String) {\n",
        "            private var pos: Int = 0\n",
        "\n",
        "            fun parseArray(): List<Any?> {\n",
        "                skipWs()\n",
        "                expect('[')\n",
        "                val list = ArrayList<Any?>()\n",
        "                skipWs()\n",
        "                if (peek() == ']') {\n",
        "                    pos++\n",
        "                    return list\n",
        "                }\n",
        "                while (true) {\n",
        "                    list.add(parseValue())\n",
        "                    skipWs()\n",
        "                    when (peek()) {\n",
        "                        ',' -> pos++\n",
        "                        ']' -> { pos++; return list }\n",
        "                        else -> error(\"expected ',' or ']' at \\$pos\")\n",
        "                    }\n",
        "                }\n",
        "            }\n",
        "\n",
        "            private fun parseObject(): Map<String, Any?> {\n",
        "                expect('{')\n",
        "                val map = LinkedHashMap<String, Any?>()\n",
        "                skipWs()\n",
        "                if (peek() == '}') {\n",
        "                    pos++\n",
        "                    return map\n",
        "                }\n",
        "                while (true) {\n",
        "                    skipWs()\n",
        "                    val key = parseString()\n",
        "                    skipWs()\n",
        "                    expect(':')\n",
        "                    map[key] = parseValue()\n",
        "                    skipWs()\n",
        "                    when (peek()) {\n",
        "                        ',' -> pos++\n",
        "                        '}' -> { pos++; return map }\n",
        "                        else -> error(\"expected ',' or '}' at \\$pos\")\n",
        "                    }\n",
        "                }\n",
        "            }\n",
        "\n",
        "            private fun parseValue(): Any? {\n",
        "                skipWs()\n",
        "                return when (peek()) {\n",
        "                    '\"' -> parseString()\n",
        "                    '{' -> parseObject()\n",
        "                    '[' -> parseArray()\n",
        "                    't' -> { expectLiteral(\"true\"); true }\n",
        "                    'f' -> { expectLiteral(\"false\"); false }\n",
        "                    'n' -> { expectLiteral(\"null\"); null }\n",
        "                    else -> parseNumber()\n",
        "                }\n",
        "            }\n",
        "\n",
        "            private fun parseString(): String {\n",
        "                expect('\"')\n",
        "                val sb = StringBuilder()\n",
        "                while (pos < input.length) {\n",
        "                    val ch = input[pos++]\n",
        "                    if (ch == '\"') return sb.toString()\n",
        "                    if (ch == '\\\\') {\n",
        "                        when (val esc = input[pos++]) {\n",
        "                            '\"', '\\\\', '/' -> sb.append(esc)\n",
        "                            'b' -> sb.append('\\b')\n",
        "                            'f' -> sb.append('\\u000c')\n",
        "                            'n' -> sb.append('\\n')\n",
        "                            'r' -> sb.append('\\r')\n",
        "                            't' -> sb.append('\\t')\n",
        "                            'u' -> {\n",
        "                                sb.append(input.substring(pos, pos + 4).toInt(16).toChar())\n",
        "                                pos += 4\n",
        "                            }\n",
        "                            else -> error(\"bad escape at \\$pos\")\n",
        "                        }\n",
        "                    } else {\n",
        "                        sb.append(ch)\n",
        "                    }\n",
        "                }\n",
        "                error(\"unterminated JSON string\")\n",
        "            }\n",
        "\n",
        "            private fun parseNumber(): Number {\n",
        "                val start = pos\n",
        "                if (peek() == '-') pos++\n",
        "                while (pos < input.length && input[pos].isDigit()) pos++\n",
        "                var isFloat = false\n",
        "                if (pos < input.length && input[pos] == '.') {\n",
        "                    isFloat = true\n",
        "                    pos++\n",
        "                    while (pos < input.length && input[pos].isDigit()) pos++\n",
        "                }\n",
        "                if (pos < input.length && (input[pos] == 'e' || input[pos] == 'E')) {\n",
        "                    isFloat = true\n",
        "                    pos++\n",
        "                    if (pos < input.length && (input[pos] == '+' || input[pos] == '-')) pos++\n",
        "                    while (pos < input.length && input[pos].isDigit()) pos++\n",
        "                }\n",
        "                val token = input.substring(start, pos)\n",
        "                return if (isFloat) token.toDouble() else token.toLong()\n",
        "            }\n",
        "\n",
        "            private fun skipWs() {\n",
        "                while (pos < input.length && input[pos] <= ' ') pos++\n",
        "            }\n",
        "\n",
        "            private fun peek(): Char {\n",
        "                if (pos >= input.length) error(\"unexpected end of JSON\")\n",
        "                return input[pos]\n",
        "            }\n",
        "\n",
        "            private fun expect(expected: Char) {\n",
        "                val actual = peek()\n",
        "                if (actual != expected) error(\"expected '\\$expected' at \\$pos\")\n",
        "                pos++\n",
        "            }\n",
        "\n",
        "            private fun expectLiteral(lit: String) {\n",
        "                if (!input.startsWith(lit, pos)) error(\"expected '\\$lit' at \\$pos\")\n",
        "                pos += lit.length\n",
        "            }\n",
        "        }\n\n",
    ));
}

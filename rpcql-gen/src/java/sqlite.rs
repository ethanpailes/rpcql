use super::{
    emit_javadoc, format_params_sig, java_ident, java_param_ident, java_string_literal,
    row_record_name, to_camel_case,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const MODULE_JSON_CHUNK_CHARS: usize = 8192;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
) -> Result<(), String> {
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Java SQLite driver `{}` (expected `rpcql-sqlite`)",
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

    out.push_str("    private static final String MODULE_JSON = buildModuleJson();\n\n");
    out.push_str("    private final Executor executor;\n\n");
    let _ = writeln!(
        out,
        "    public {client_name}(Executor executor) {{\n        this.executor = Objects.requireNonNull(executor, \"executor\");\n    }}\n"
    );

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
            imports,
            needs_json_writer,
            &mut needs_base64,
        )?;
    }

    for m in &ctx.interface.modifications {
        match &m.returns {
            InterfaceModReturn::Count => {
                emit_javadoc(out, m.doc.as_deref(), "    ");
                let sig = format_params_sig(&m.params, ctx, imports)?;
                let method = java_ident(&to_camel_case(&m.name));
                let _ = writeln!(out, "    public long {method}({sig}) {{");
                emit_args_json(out, &m.params, needs_json_writer);
                let _ = writeln!(
                    out,
                    "        return executor.modCountJson(MODULE_JSON, {}, _rpcqlArgs);",
                    java_string_literal(&m.name)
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
                    imports,
                    needs_json_writer,
                    &mut needs_base64,
                )?;
            }
        }
    }

    // Split MODULE_JSON across StringBuilder.append calls to stay under the JVM's 65,535-byte
    // CONSTANT_Utf8 literal limit even for large compiled modules.
    let _ = writeln!(
        out,
        "    private static String buildModuleJson() {{\n        StringBuilder sb = new StringBuilder({});",
        module_json.len()
    );
    let mut start = 0usize;
    let mut count = 0usize;
    for (byte_idx, _) in module_json.char_indices() {
        if count == MODULE_JSON_CHUNK_CHARS {
            let chunk = &module_json[start..byte_idx];
            let _ = writeln!(out, "        sb.append({});", java_string_literal(chunk));
            start = byte_idx;
            count = 0;
        }
        count += 1;
    }
    if start < module_json.len() || module_json.is_empty() {
        let _ = writeln!(
            out,
            "        sb.append({});",
            java_string_literal(&module_json[start..])
        );
    }
    out.push_str("        return sb.toString();\n    }\n\n");

    if has_rows_method {
        imports.insert("java.util.ArrayList".to_string());
        imports.insert("java.util.LinkedHashMap".to_string());
        imports.insert("java.util.List".to_string());
        imports.insert("java.util.Map".to_string());
        if needs_base64 {
            imports.insert("java.util.Base64".to_string());
        }
        emit_json_parser(out, needs_base64);
    }

    Ok(())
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
    imports: &mut BTreeSet<String>,
    needs_json_writer: &mut bool,
    needs_base64: &mut bool,
) -> Result<(), String> {
    imports.insert("java.util.List".to_string());
    imports.insert("java.util.ArrayList".to_string());
    emit_javadoc(out, doc, "    ");
    let sig = format_params_sig(params, ctx, imports)?;
    let method = java_ident(&to_camel_case(name));
    let row_name = row_record_name(name);
    let _ = writeln!(out, "    public List<{row_name}> {method}({sig}) {{");
    emit_args_json(out, params, needs_json_writer);
    let _ = writeln!(
        out,
        "        String _rpcqlRaw = executor.{exec_method}(MODULE_JSON, {}, _rpcqlArgs);",
        java_string_literal(name)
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
    out.push_str("        }\n        return _rpcqlOut;\n    }\n\n");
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

fn emit_json_parser(out: &mut String, needs_base64: bool) {
    if needs_base64 {
        out.push_str(concat!(
            "    private static byte[] decodeBase64(Object value) {\n",
            "        if (value == null) return null;\n",
            "        return Base64.getDecoder().decode((String) value);\n",
            "    }\n\n",
        ));
    }
    out.push_str(concat!(
        "    private static final class JsonParser {\n",
        "        private final String input;\n",
        "        private int pos;\n",
        "\n",
        "        JsonParser(String input) {\n",
        "            this.input = input;\n",
        "        }\n",
        "\n",
        "        List<Object> parseArray() {\n",
        "            skipWs();\n",
        "            expect('[');\n",
        "            List<Object> list = new ArrayList<>();\n",
        "            skipWs();\n",
        "            if (peek() == ']') {\n",
        "                pos++;\n",
        "                return list;\n",
        "            }\n",
        "            while (true) {\n",
        "                list.add(parseValue());\n",
        "                skipWs();\n",
        "                char ch = peek();\n",
        "                if (ch == ',') {\n",
        "                    pos++;\n",
        "                } else if (ch == ']') {\n",
        "                    pos++;\n",
        "                    return list;\n",
        "                } else {\n",
        "                    throw new IllegalStateException(\"expected ',' or ']' at \" + pos);\n",
        "                }\n",
        "            }\n",
        "        }\n",
        "\n",
        "        private Map<String, Object> parseObject() {\n",
        "            expect('{');\n",
        "            Map<String, Object> map = new LinkedHashMap<>();\n",
        "            skipWs();\n",
        "            if (peek() == '}') {\n",
        "                pos++;\n",
        "                return map;\n",
        "            }\n",
        "            while (true) {\n",
        "                skipWs();\n",
        "                String key = parseString();\n",
        "                skipWs();\n",
        "                expect(':');\n",
        "                map.put(key, parseValue());\n",
        "                skipWs();\n",
        "                char ch = peek();\n",
        "                if (ch == ',') {\n",
        "                    pos++;\n",
        "                } else if (ch == '}') {\n",
        "                    pos++;\n",
        "                    return map;\n",
        "                } else {\n",
        "                    throw new IllegalStateException(\"expected ',' or '}' at \" + pos);\n",
        "                }\n",
        "            }\n",
        "        }\n",
        "\n",
        "        private Object parseValue() {\n",
        "            skipWs();\n",
        "            char ch = peek();\n",
        "            return switch (ch) {\n",
        "                case '\"' -> parseString();\n",
        "                case '{' -> parseObject();\n",
        "                case '[' -> parseArray();\n",
        "                case 't' -> { expectLiteral(\"true\"); yield Boolean.TRUE; }\n",
        "                case 'f' -> { expectLiteral(\"false\"); yield Boolean.FALSE; }\n",
        "                case 'n' -> { expectLiteral(\"null\"); yield null; }\n",
        "                default -> parseNumber();\n",
        "            };\n",
        "        }\n",
        "\n",
        "        private String parseString() {\n",
        "            expect('\"');\n",
        "            StringBuilder sb = new StringBuilder();\n",
        "            while (pos < input.length()) {\n",
        "                char ch = input.charAt(pos++);\n",
        "                if (ch == '\"') return sb.toString();\n",
        "                if (ch == '\\\\') {\n",
        "                    char esc = input.charAt(pos++);\n",
        "                    switch (esc) {\n",
        "                        case '\"', '\\\\', '/' -> sb.append(esc);\n",
        "                        case 'b' -> sb.append('\\b');\n",
        "                        case 'f' -> sb.append('\\f');\n",
        "                        case 'n' -> sb.append('\\n');\n",
        "                        case 'r' -> sb.append('\\r');\n",
        "                        case 't' -> sb.append('\\t');\n",
        "                        case 'u' -> {\n",
        "                            sb.append((char) Integer.parseInt(input.substring(pos, pos + 4), 16));\n",
        "                            pos += 4;\n",
        "                        }\n",
        "                        default -> throw new IllegalStateException(\"bad escape at \" + pos);\n",
        "                    }\n",
        "                } else {\n",
        "                    sb.append(ch);\n",
        "                }\n",
        "            }\n",
        "            throw new IllegalStateException(\"unterminated JSON string\");\n",
        "        }\n",
        "\n",
        "        private Number parseNumber() {\n",
        "            int start = pos;\n",
        "            if (peek() == '-') pos++;\n",
        "            while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;\n",
        "            boolean isFloat = false;\n",
        "            if (pos < input.length() && input.charAt(pos) == '.') {\n",
        "                isFloat = true;\n",
        "                pos++;\n",
        "                while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;\n",
        "            }\n",
        "            if (pos < input.length() && (input.charAt(pos) == 'e' || input.charAt(pos) == 'E')) {\n",
        "                isFloat = true;\n",
        "                pos++;\n",
        "                if (pos < input.length() && (input.charAt(pos) == '+' || input.charAt(pos) == '-')) pos++;\n",
        "                while (pos < input.length() && Character.isDigit(input.charAt(pos))) pos++;\n",
        "            }\n",
        "            String token = input.substring(start, pos);\n",
        "            return isFloat ? Double.parseDouble(token) : Long.parseLong(token);\n",
        "        }\n",
        "\n",
        "        private void skipWs() {\n",
        "            while (pos < input.length() && input.charAt(pos) <= ' ') pos++;\n",
        "        }\n",
        "\n",
        "        private char peek() {\n",
        "            if (pos >= input.length()) throw new IllegalStateException(\"unexpected end of JSON\");\n",
        "            return input.charAt(pos);\n",
        "        }\n",
        "\n",
        "        private void expect(char expected) {\n",
        "            char actual = peek();\n",
        "            if (actual != expected) {\n",
        "                throw new IllegalStateException(\"expected '\" + expected + \"' at \" + pos);\n",
        "            }\n",
        "            pos++;\n",
        "        }\n",
        "\n",
        "        private void expectLiteral(String lit) {\n",
        "            if (!input.startsWith(lit, pos)) {\n",
        "                throw new IllegalStateException(\"expected '\" + lit + \"' at \" + pos);\n",
        "            }\n",
        "            pos += lit.length();\n",
        "        }\n",
        "    }\n\n",
    ));
}

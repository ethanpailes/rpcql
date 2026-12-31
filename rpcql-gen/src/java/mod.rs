mod mysql;
mod postgres;
mod sqlite;

use crate::backend::{
    GenContext, LanguageBackend, has_entries, is_empty_slice, partition_modules, pascal_case,
};
use crate::interface::{
    InterfaceEnum, InterfaceField, InterfaceModReturn, InterfaceStruct, InterfaceType,
    InterfaceVariantKind,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::PathBuf;

const MODULE_JSON_CHUNK_CHARS: usize = 8192;

pub(super) struct ModuleLayout<'a> {
    pub(super) base_pkg: &'a str,
    pub(super) root_mod_name: &'a str,
    pub(super) root_client_override: Option<&'a str>,
}

pub struct JavaBackend;

impl LanguageBackend for JavaBackend {
    fn name(&self) -> &'static str {
        "java"
    }

    fn default_driver(&self, dialect: &str) -> Result<&'static str, String> {
        match dialect {
            "postgres" => Ok("jdbc"),
            "sqlite" => Ok("rpcql-sqlite"),
            "mysql" => Ok("jdbc"),
            other => Err(format!(
                "unsupported dialect `{other}` for Java backend (expected `postgres`, `sqlite`, or `mysql`)"
            )),
        }
    }

    fn generate(&self, ctx: &GenContext<'_>) -> Result<String, String> {
        let pkg_name = ctx
            .package_name_override
            .or(ctx.config.java.package_name.as_deref())
            .unwrap_or("rpcql");
        let root_client_override = ctx
            .client_name_override
            .or(ctx.config.java.client_name.as_deref());
        let layout = ModuleLayout {
            base_pkg: pkg_name,
            root_mod_name: ctx.module_name,
            root_client_override,
        };
        generate_unit(ctx, &layout, true)
    }

    fn generate_multi(&self, ctx: &GenContext<'_>) -> Result<BTreeMap<PathBuf, String>, String> {
        let base_pkg = ctx
            .package_name_override
            .or(ctx.config.java.package_name.as_deref())
            .unwrap_or("rpcql");
        validate_java_package(base_pkg)?;

        let root_client_override = ctx
            .client_name_override
            .or(ctx.config.java.client_name.as_deref());

        let part = partition_modules(ctx.interface);
        let has_non_root = part
            .modules
            .iter()
            .any(|(path, slice)| !path.is_empty() && !is_empty_slice(slice));
        if root_client_override.is_some() && has_non_root {
            return Err(
                "client_name cannot be overridden when generating multiple Java modules"
                    .to_string(),
            );
        }

        let layout = ModuleLayout {
            base_pkg,
            root_mod_name: ctx.module_name,
            root_client_override,
        };

        let mut files = BTreeMap::new();
        let any_entries = part.modules.values().any(has_entries);
        let shared_expr = if let Some(json) = ctx.module_json
            && any_entries
            && matches!(ctx.interface.dialect.as_str(), "sqlite" | "mysql")
        {
            files.insert(
                PathBuf::from("RpcqlModule.java"),
                emit_rpcql_module_class(base_pkg, json),
            );
            Some(format!("{base_pkg}.RpcqlModule.MODULE_JSON"))
        } else {
            None
        };

        for (path, slice) in &part.modules {
            if is_empty_slice(slice) {
                continue;
            }
            let (pkg, class_name, rel_path) =
                java_module_coords(base_pkg, path, ctx.module_name, root_client_override);
            let sub_ctx = GenContext {
                module_name: ctx.module_name,
                client_name_override: Some(&class_name),
                package_name_override: Some(&pkg),
                interface: slice,
                all_interface: ctx.all_interface,
                current_module: path,
                shared_module_expr: shared_expr.as_deref(),
                go_import_prefix: ctx.go_import_prefix,
                module_json: ctx.module_json,
                driver: ctx.driver,
                pg_schema: ctx.pg_schema,
                config: ctx.config,
            };
            let content = generate_unit(&sub_ctx, &layout, has_entries(slice))?;
            files.insert(rel_path, content);
        }

        Ok(files)
    }
}

fn generate_unit(
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    include_client: bool,
) -> Result<String, String> {
    let pkg_name = ctx
        .package_name_override
        .or(ctx.config.java.package_name.as_deref())
        .unwrap_or("rpcql");
    validate_java_package(pkg_name)?;

    let client_name = ctx
        .client_name_override
        .or(ctx.config.java.client_name.as_deref())
        .map(String::from)
        .unwrap_or_else(|| format!("{}Client", pascal_case(ctx.module_name)));

    let mut imports: BTreeSet<String> = BTreeSet::new();
    let mut needs_json_writer = false;
    let mut body = String::new();

    if !include_client {
        let _ = writeln!(body, "    private {client_name}() {{}}\n");
    }

    for st in &ctx.interface.structs {
        emit_struct(&mut body, st, ctx, layout, &mut imports)?;
    }

    for en in &ctx.interface.enums {
        emit_enum(&mut body, en, ctx, layout, &mut imports)?;
    }

    for q in &ctx.interface.queries {
        let row_name = row_record_name(&q.name);
        let doc = format!("Output row for query {{@code {}}}.", q.name);
        emit_row_record(
            &mut body,
            &row_name,
            &doc,
            &q.returns.fields,
            ctx,
            layout,
            &mut imports,
        )?;
    }

    for m in &ctx.interface.modifications {
        if let InterfaceModReturn::Rows { fields } = &m.returns {
            let row_name = row_record_name(&m.name);
            let doc = format!("Output row for modify {{@code {}}}.", m.name);
            emit_row_record(&mut body, &row_name, &doc, fields, ctx, layout, &mut imports)?;
        }
    }

    if include_client {
        imports.insert("java.util.Objects".to_string());
        match ctx.interface.dialect.as_str() {
            "postgres" => postgres::emit_client(
                &mut body,
                &client_name,
                ctx,
                layout,
                &mut imports,
                &mut needs_json_writer,
            )?,
            "sqlite" => sqlite::emit_client(
                &mut body,
                &client_name,
                ctx,
                layout,
                &mut imports,
                &mut needs_json_writer,
            )?,
            "mysql" => mysql::emit_client(
                &mut body,
                &client_name,
                ctx,
                layout,
                &mut imports,
                &mut needs_json_writer,
            )?,
            other => return Err(format!("unsupported dialect `{other}` for Java backend")),
        }
    }

    if needs_json_writer {
        emit_json_writer(&mut body, ctx, layout, &mut imports);
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// @generated by rpcql-gen (dialect: {}, driver: {}, format_version: {}, content_hash: {}).",
        ctx.interface.dialect,
        ctx.driver,
        ctx.interface.format_version,
        ctx.interface.content_hash
    );
    out.push_str("// Do not edit by hand.\n\n");
    let _ = writeln!(out, "package {pkg_name};\n");

    for imp in &imports {
        let _ = writeln!(out, "import {imp};");
    }
    if !imports.is_empty() {
        out.push('\n');
    }

    let _ = writeln!(out, "public final class {client_name} {{");
    out.push_str(&body);
    out.push_str("}\n");
    Ok(out)
}

fn java_module_coords(
    base_pkg: &str,
    module: &[String],
    root_mod_name: &str,
    root_client_override: Option<&str>,
) -> (String, String, PathBuf) {
    if module.is_empty() {
        let class_name = root_client_override
            .map(String::from)
            .unwrap_or_else(|| format!("{}Client", pascal_case(root_mod_name)));
        let file = PathBuf::from(format!("{class_name}.java"));
        (base_pkg.to_string(), class_name, file)
    } else {
        let parent = &module[..module.len() - 1];
        let last = &module[module.len() - 1];
        let package = if parent.is_empty() {
            base_pkg.to_string()
        } else {
            format!("{base_pkg}.{}", parent.join("."))
        };
        let class_name = format!("{}Client", pascal_case(last));
        let mut file = PathBuf::new();
        for seg in parent {
            file.push(seg);
        }
        file.push(format!("{class_name}.java"));
        (package, class_name, file)
    }
}

fn format_type_ref(
    module: &[String],
    name: &str,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
) -> String {
    let java_type_name = java_ident(&to_pascal_case(name));
    if module == ctx.current_module {
        java_type_name
    } else {
        let (target_pkg, target_class, _) = java_module_coords(
            layout.base_pkg,
            module,
            layout.root_mod_name,
            layout.root_client_override,
        );
        format!("{target_pkg}.{target_class}.{java_type_name}")
    }
}

fn emit_rpcql_module_class(base_pkg: &str, module_json: &str) -> String {
    let mut out = String::new();
    out.push_str("// @generated by rpcql-gen. Do not edit by hand.\n\n");
    let _ = writeln!(out, "package {base_pkg};\n");
    out.push_str("public final class RpcqlModule {\n");
    out.push_str("    public static final String MODULE_JSON = buildModuleJson();\n\n");
    out.push_str("    private RpcqlModule() {}\n\n");
    emit_build_module_json(&mut out, module_json);
    out.push_str("}\n");
    out
}

pub(super) fn emit_build_module_json(out: &mut String, module_json: &str) {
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
}

fn emit_struct(
    out: &mut String,
    st: &InterfaceStruct,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<(), String> {
    emit_javadoc(out, st.doc.as_deref(), "    ");
    let name = java_ident(&to_pascal_case(&st.name));
    let tp = fmt_type_params(&st.type_params);
    if st.fields.is_empty() {
        let _ = writeln!(out, "    public record {name}{tp}() {{}}\n");
        return Ok(());
    }
    let _ = writeln!(out, "    public record {name}{tp}(");
    for (idx, f) in st.fields.iter().enumerate() {
        let fname = java_ident(&to_camel_case(&f.name));
        let ty_str = format_java_type(&f.ty, false, ctx, layout, imports)?;
        let comma = if idx + 1 < st.fields.len() { "," } else { "" };
        let _ = writeln!(out, "        {ty_str} {fname}{comma}");
    }
    out.push_str("    ) {}\n\n");
    Ok(())
}

fn emit_enum(
    out: &mut String,
    en: &InterfaceEnum,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<(), String> {
    let is_all_unit = is_unit_enum(en);
    let name = java_ident(&to_pascal_case(&en.name));

    if is_all_unit {
        emit_javadoc(out, en.doc.as_deref(), "    ");
        let _ = writeln!(out, "    public enum {name} {{");
        for (idx, v) in en.variants.iter().enumerate() {
            emit_javadoc(out, v.doc.as_deref(), "        ");
            let vname = java_ident(&to_screaming_snake_case(&v.name));
            let term = if idx + 1 < en.variants.len() { "," } else { ";" };
            let _ = writeln!(out, "        {vname}({}){term}", java_string_literal(&v.name));
        }
        if en.variants.is_empty() {
            out.push_str("        ;\n");
        }
        out.push_str("\n        private final String wireValue;\n\n");
        let _ = writeln!(
            out,
            "        {name}(String wireValue) {{\n            this.wireValue = wireValue;\n        }}\n"
        );
        out.push_str("        public String wireValue() {\n            return wireValue;\n        }\n    }\n\n");
        return Ok(());
    }

    let tp = fmt_type_params(&en.type_params);
    emit_javadoc(out, en.doc.as_deref(), "    ");
    if en.variants.is_empty() {
        let _ = writeln!(out, "    public interface {name}{tp} {{}}\n");
        return Ok(());
    }
    let permits: Vec<String> = en
        .variants
        .iter()
        .map(|v| format!("{name}.{}", java_ident(&to_pascal_case(&v.name))))
        .collect();
    let _ = writeln!(
        out,
        "    public sealed interface {name}{tp} permits {} {{",
        permits.join(", ")
    );
    for v in &en.variants {
        emit_javadoc(out, v.doc.as_deref(), "        ");
        let vname = java_ident(&to_pascal_case(&v.name));
        match &v.kind {
            InterfaceVariantKind::Unit => {
                let _ = writeln!(out, "        record {vname}{tp}() implements {name}{tp} {{}}");
            }
            InterfaceVariantKind::Tuple { fields } if fields.len() == 1 => {
                let ty_str = format_java_type(&fields[0], false, ctx, layout, imports)?;
                let _ = writeln!(
                    out,
                    "        record {vname}{tp}({ty_str} value) implements {name}{tp} {{}}"
                );
            }
            InterfaceVariantKind::Tuple { fields } => {
                let mut parts = Vec::with_capacity(fields.len());
                for (i, fty) in fields.iter().enumerate() {
                    let ty_str = format_java_type(fty, false, ctx, layout, imports)?;
                    parts.push(format!("{ty_str} field{i}"));
                }
                let _ = writeln!(
                    out,
                    "        record {vname}{tp}({}) implements {name}{tp} {{}}",
                    parts.join(", ")
                );
            }
            InterfaceVariantKind::Struct { fields } => {
                let mut parts = Vec::with_capacity(fields.len());
                for f in fields {
                    let ty_str = format_java_type(&f.ty, false, ctx, layout, imports)?;
                    let fname = java_ident(&to_camel_case(&f.name));
                    parts.push(format!("{ty_str} {fname}"));
                }
                let _ = writeln!(
                    out,
                    "        record {vname}{tp}({}) implements {name}{tp} {{}}",
                    parts.join(", ")
                );
            }
        }
    }
    out.push_str("    }\n\n");
    Ok(())
}

fn emit_row_record(
    out: &mut String,
    row_name: &str,
    doc: &str,
    fields: &BTreeMap<String, InterfaceType>,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<(), String> {
    emit_javadoc(out, Some(doc), "    ");
    if fields.is_empty() {
        let _ = writeln!(out, "    public record {row_name}() {{}}\n");
        return Ok(());
    }
    let _ = writeln!(out, "    public record {row_name}(");
    let total = fields.len();
    for (idx, (cname, cty)) in fields.iter().enumerate() {
        let fname = java_ident(&to_camel_case(cname));
        let ty_str = format_java_type(cty, false, ctx, layout, imports)?;
        let comma = if idx + 1 < total { "," } else { "" };
        let _ = writeln!(out, "        {ty_str} {fname}{comma}");
    }
    out.push_str("    ) {}\n\n");
    Ok(())
}

fn emit_json_writer(
    out: &mut String,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) {
    imports.insert("java.util.HexFormat".to_string());
    imports.insert("java.util.List".to_string());
    imports.insert("java.util.Map".to_string());

    out.push_str(concat!(
        "    private static String toJson(Object value) {\n",
        "        StringBuilder sb = new StringBuilder();\n",
        "        writeJsonValue(sb, value);\n",
        "        return sb.toString();\n",
        "    }\n",
        "\n",
        "    private static void writeJsonValue(StringBuilder sb, Object value) {\n",
        "        if (value == null) {\n",
        "            sb.append(\"null\");\n",
        "            return;\n",
        "        }\n",
    ));

    for st in &ctx.all_interface.structs {
        let name = format_type_ref(&st.module, &st.name, ctx, layout);
        let wc = fmt_wildcards(st.type_params.len());
        let _ = writeln!(out, "        if (value instanceof {name}{wc} v) {{");
        out.push_str("            sb.append('{');\n");
        for (idx, f) in st.fields.iter().enumerate() {
            if idx > 0 {
                out.push_str("            sb.append(',');\n");
            }
            let _ = writeln!(
                out,
                "            writeJsonString(sb, {});\n            sb.append(':');",
                java_string_literal(&f.name)
            );
            let accessor = format!("v.{}()", java_ident(&to_camel_case(&f.name)));
            if matches!(f.ty, InterfaceType::List { .. }) {
                let _ = writeln!(
                    out,
                    "            if ({accessor} == null) {{ sb.append(\"[]\"); }} else {{ writeJsonValue(sb, {accessor}); }}"
                );
            } else {
                let _ = writeln!(out, "            writeJsonValue(sb, {accessor});");
            }
        }
        out.push_str("            sb.append('}');\n            return;\n        }\n");
    }

    for en in &ctx.all_interface.enums {
        let name = format_type_ref(&en.module, &en.name, ctx, layout);
        if is_unit_enum(en) {
            let _ = writeln!(
                out,
                "        if (value instanceof {name} v) {{\n            writeJsonString(sb, v.wireValue());\n            return;\n        }}"
            );
            continue;
        }
        let wc = fmt_wildcards(en.type_params.len());
        for v in &en.variants {
            let vname = java_ident(&to_pascal_case(&v.name));
            let _ = writeln!(out, "        if (value instanceof {name}.{vname}{wc} v) {{");
            match &v.kind {
                InterfaceVariantKind::Unit => {
                    let _ = writeln!(
                        out,
                        "            writeJsonString(sb, {});",
                        java_string_literal(&v.name)
                    );
                }
                InterfaceVariantKind::Tuple { fields } if fields.len() == 1 => {
                    let _ = writeln!(
                        out,
                        "            sb.append('{{'); writeJsonString(sb, {}); sb.append(':');",
                        java_string_literal(&v.name)
                    );
                    out.push_str("            writeJsonValue(sb, v.value());\n            sb.append('}');\n");
                }
                InterfaceVariantKind::Tuple { fields } => {
                    let _ = writeln!(
                        out,
                        "            sb.append('{{'); writeJsonString(sb, {}); sb.append(\":[\");",
                        java_string_literal(&v.name)
                    );
                    for i in 0..fields.len() {
                        if i > 0 {
                            out.push_str("            sb.append(',');\n");
                        }
                        let _ = writeln!(out, "            writeJsonValue(sb, v.field{i}());");
                    }
                    out.push_str("            sb.append(\"]}\");\n");
                }
                InterfaceVariantKind::Struct { fields } => {
                    let _ = writeln!(
                        out,
                        "            sb.append('{{'); writeJsonString(sb, {}); sb.append(\":{{\");",
                        java_string_literal(&v.name)
                    );
                    for (idx, f) in fields.iter().enumerate() {
                        if idx > 0 {
                            out.push_str("            sb.append(',');\n");
                        }
                        let accessor = format!("v.{}()", java_ident(&to_camel_case(&f.name)));
                        let _ = writeln!(
                            out,
                            "            writeJsonString(sb, {}); sb.append(':');",
                            java_string_literal(&f.name)
                        );
                        if matches!(f.ty, InterfaceType::List { .. }) {
                            let _ = writeln!(
                                out,
                                "            if ({accessor} == null) {{ sb.append(\"[]\"); }} else {{ writeJsonValue(sb, {accessor}); }}"
                            );
                        } else {
                            let _ = writeln!(out, "            writeJsonValue(sb, {accessor});");
                        }
                    }
                    out.push_str("            sb.append(\"}}\");\n");
                }
            }
            out.push_str("            return;\n        }\n");
        }
    }

    out.push_str(concat!(
        "        if (value instanceof Boolean b) {\n",
        "            sb.append(b);\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof Number n) {\n",
        "            sb.append(n);\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof String s) {\n",
        "            writeJsonString(sb, s);\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof byte[] bytes) {\n",
        "            sb.append(\"\\\"\\\\\\\\x\").append(HexFormat.of().formatHex(bytes)).append('\\\"');\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof List<?> list) {\n",
        "            sb.append('[');\n",
        "            for (int i = 0; i < list.size(); i++) {\n",
        "                if (i > 0) sb.append(',');\n",
        "                writeJsonValue(sb, list.get(i));\n",
        "            }\n",
        "            sb.append(']');\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof Object[] arr) {\n",
        "            sb.append('[');\n",
        "            for (int i = 0; i < arr.length; i++) {\n",
        "                if (i > 0) sb.append(',');\n",
        "                writeJsonValue(sb, arr[i]);\n",
        "            }\n",
        "            sb.append(']');\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof Map<?, ?> map) {\n",
        "            sb.append('{');\n",
        "            boolean first = true;\n",
        "            for (Map.Entry<?, ?> entry : map.entrySet()) {\n",
        "                if (!first) sb.append(',');\n",
        "                first = false;\n",
        "                writeJsonString(sb, String.valueOf(entry.getKey()));\n",
        "                sb.append(':');\n",
        "                writeJsonValue(sb, entry.getValue());\n",
        "            }\n",
        "            sb.append('}');\n",
        "            return;\n",
        "        }\n",
        "        if (value instanceof Enum<?> e) {\n",
        "            writeJsonString(sb, e.name());\n",
        "            return;\n",
        "        }\n",
        "        writeJsonString(sb, value.toString());\n",
        "    }\n",
        "\n",
        "    private static void writeJsonString(StringBuilder sb, String value) {\n",
        "        sb.append('\"');\n",
        "        for (int i = 0; i < value.length(); i++) {\n",
        "            char ch = value.charAt(i);\n",
        "            switch (ch) {\n",
        "                case '\"' -> sb.append(\"\\\\\\\"\");\n",
        "                case '\\\\' -> sb.append(\"\\\\\\\\\");\n",
        "                case '\\b' -> sb.append(\"\\\\b\");\n",
        "                case '\\f' -> sb.append(\"\\\\f\");\n",
        "                case '\\n' -> sb.append(\"\\\\n\");\n",
        "                case '\\r' -> sb.append(\"\\\\r\");\n",
        "                case '\\t' -> sb.append(\"\\\\t\");\n",
        "                default -> {\n",
        "                    if (ch < 0x20) {\n",
        "                        sb.append(String.format(\"\\\\u%04x\", (int) ch));\n",
        "                    } else {\n",
        "                        sb.append(ch);\n",
        "                    }\n",
        "                }\n",
        "            }\n",
        "        }\n",
        "        sb.append('\"');\n",
        "    }\n",
    ));
}

pub(super) fn is_unit_enum(en: &InterfaceEnum) -> bool {
    en.type_params.is_empty()
        && en
            .variants
            .iter()
            .all(|v| matches!(v.kind, InterfaceVariantKind::Unit))
}

pub(super) fn row_record_name(name: &str) -> String {
    format!("{}Row", to_pascal_case(name))
}

pub(super) fn format_params_sig(
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<String, String> {
    let mut parts = Vec::with_capacity(params.len());
    for p in params {
        let pname = java_param_ident(&to_camel_case(&p.name));
        let ty_str = format_java_type(&p.ty, false, ctx, layout, imports)?;
        parts.push(format!("{ty_str} {pname}"));
    }
    Ok(parts.join(", "))
}

pub(super) fn format_java_type(
    ty: &InterfaceType,
    boxed: bool,
    ctx: &GenContext<'_>,
    layout: &ModuleLayout<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<String, String> {
    match ty {
        InterfaceType::Scalar { name } => {
            let raw = match ctx.interface.dialect.as_str() {
                "postgres" => ctx.config.java_pg_scalar(name).to_string(),
                "sqlite" => ctx.config.java_sqlite_scalar(name)?.to_string(),
                "mysql" => ctx.config.java_mysql_scalar(name).to_string(),
                other => return Err(format!("unsupported dialect `{other}`")),
            };
            Ok(if boxed { box_primitive(&raw) } else { raw })
        }
        InterfaceType::Maybe { inner } => format_java_type(inner, true, ctx, layout, imports),
        InterfaceType::List { inner } => {
            imports.insert("java.util.List".to_string());
            let inner_str = format_java_type(inner, true, ctx, layout, imports)?;
            Ok(format!("List<{inner_str}>"))
        }
        InterfaceType::Unit => Ok("Void".to_string()),
        InterfaceType::Tuple { .. } => {
            imports.insert("java.util.List".to_string());
            Ok("List<Object>".to_string())
        }
        InterfaceType::Struct { module, name, args }
        | InterfaceType::Enum { module, name, args } => {
            let base = format_type_ref(module, name, ctx, layout);
            if args.is_empty() {
                Ok(base)
            } else {
                let parts = args
                    .iter()
                    .map(|a| format_java_type(a, true, ctx, layout, imports))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!("{base}<{}>", parts.join(", ")))
            }
        }
        InterfaceType::TypeParam { name } => Ok(name.clone()),
        InterfaceType::Record { .. } | InterfaceType::Rel { .. } => Err(
            "composite/single-row relation types are not yet supported by `rpcql-gen`".to_string(),
        ),
    }
}

fn box_primitive(ty: &str) -> String {
    match ty {
        "boolean" => "Boolean".to_string(),
        "long" => "Long".to_string(),
        "int" => "Integer".to_string(),
        "short" => "Short".to_string(),
        "byte" => "Byte".to_string(),
        "double" => "Double".to_string(),
        "float" => "Float".to_string(),
        "char" => "Character".to_string(),
        other => other.to_string(),
    }
}

fn fmt_type_params(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!("<{}>", params.join(", "))
    }
}

fn fmt_wildcards(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!("<{}>", vec!["?"; count].join(", "))
    }
}

pub(super) fn emit_javadoc(out: &mut String, doc: Option<&str>, indent: &str) {
    let Some(raw) = doc else {
        return;
    };
    let trimmed = raw.trim_end();
    if trimmed.is_empty() {
        return;
    }
    let escaped = trimmed.replace("*/", "*&#47;");
    if !escaped.contains('\n') {
        let _ = writeln!(out, "{indent}/** {escaped} */");
    } else {
        let _ = writeln!(out, "{indent}/**");
        for line in escaped.lines() {
            if line.is_empty() {
                let _ = writeln!(out, "{indent} *");
            } else {
                let _ = writeln!(out, "{indent} * {line}");
            }
        }
        let _ = writeln!(out, "{indent} */");
    }
}

pub(super) fn java_string_literal(s: &str) -> String {
    serde_json::to_string(s).expect("string serialization is infallible")
}

pub(super) fn to_pascal_case(s: &str) -> String {
    let mut out = String::new();
    let mut cap_next = true;
    for ch in s.chars() {
        if ch == '_' || ch == '-' || ch == ' ' {
            cap_next = true;
        } else if cap_next {
            out.extend(ch.to_uppercase());
            cap_next = false;
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "Module".to_string()
    } else {
        out
    }
}

pub(super) fn to_camel_case(s: &str) -> String {
    let pascal = to_pascal_case(s);
    let mut chars = pascal.chars();
    let Some(first) = chars.next() else {
        return "arg".to_string();
    };
    let mut out: String = first.to_lowercase().collect();
    out.push_str(chars.as_str());
    out
}

fn to_screaming_snake_case(s: &str) -> String {
    let mut out = String::new();
    let mut prev_lower_or_digit = false;
    let mut prev_upper = false;
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '_' || ch == '-' || ch == ' ' {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            prev_lower_or_digit = false;
            prev_upper = false;
            continue;
        }
        if ch.is_uppercase() {
            let next_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            if !out.is_empty()
                && !out.ends_with('_')
                && (prev_lower_or_digit || (prev_upper && next_lower))
            {
                out.push('_');
            }
            out.extend(ch.to_uppercase());
            prev_lower_or_digit = false;
            prev_upper = true;
        } else {
            out.extend(ch.to_uppercase());
            prev_lower_or_digit = ch.is_alphanumeric();
            prev_upper = false;
        }
    }
    if out.is_empty() {
        "VALUE".to_string()
    } else {
        out
    }
}

fn validate_java_package(pkg: &str) -> Result<(), String> {
    if pkg.is_empty() {
        return Err("Java package name must not be empty".to_string());
    }
    for seg in pkg.split('.') {
        let mut chars = seg.chars();
        let valid = match chars.next() {
            Some(first) if first.is_ascii_alphabetic() || first == '_' || first == '$' => {
                chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            }
            _ => false,
        };
        if !valid || is_java_keyword(seg) {
            return Err(format!("invalid Java package name `{pkg}`"));
        }
    }
    Ok(())
}

pub(super) fn java_ident(name: &str) -> String {
    if is_java_keyword(name) {
        format!("{name}_")
    } else {
        name.to_string()
    }
}

pub(super) fn java_param_ident(name: &str) -> String {
    if is_java_keyword(name) || name.starts_with("_rpcql") {
        format!("{name}_")
    } else {
        name.to_string()
    }
}

fn is_java_keyword(s: &str) -> bool {
    matches!(
        s,
        "_" | "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "false"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "null"
            | "package"
            | "permits"
            | "private"
            | "protected"
            | "public"
            | "record"
            | "return"
            | "sealed"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "true"
            | "try"
            | "var"
            | "void"
            | "volatile"
            | "while"
            | "yield"
    )
}

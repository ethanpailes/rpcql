use super::{
    emit_base64_decoder, emit_doc, enum_fn_name, fmt_type_params, format_rust_type,
    make_raw_string_literal, qualify_type_path, row_struct_name, rust_ident, struct_fn_name,
    type_contains_scalar, TypeGraph,
};
use crate::backend::GenContext;
use crate::interface::{
    InterfaceModReturn, InterfaceType, InterfaceVariantKind, RowCardinality,
};
use std::collections::HashMap;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    graph: &TypeGraph,
    ctx: &GenContext<'_>,
    skip_module_json_const: bool,
) -> Result<(), String> {
    if ctx.driver != "rusqlite" {
        return Err(format!(
            "unsupported SQLite driver `{}` (expected `rusqlite`)",
            ctx.driver
        ));
    }

    if !skip_module_json_const {
        if let Some(expr) = ctx.shared_module_expr {
            let _ = writeln!(
                out,
                "#[allow(dead_code)]\nconst __RPCQL_MODULE_JSON: &str = {expr};\n"
            );
        } else {
            let module_json = ctx.module_json.ok_or_else(|| {
                "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                    .to_string()
            })?;
            let raw_lit = make_raw_string_literal(module_json);
            let _ = writeln!(
                out,
                "#[allow(dead_code)]\nconst __RPCQL_MODULE_JSON: &str = {raw_lit};\n"
            );
        }
    }

    out.push_str(
        "#[allow(dead_code, clippy::all)]\n\
#[derive(Debug)]\n\
pub enum Error {\n    \
Module(String),\n    \
Sqlite(rpcql_sqlite::SqliteError),\n    \
Decode(String),\n\
}\n\n\
impl std::fmt::Display for Error {\n    \
fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n        \
match self {\n            \
Self::Module(msg) => write!(f, \"rpcql module error: {msg}\"),\n            \
Self::Sqlite(e) => write!(f, \"{e}\"),\n            \
Self::Decode(msg) => write!(f, \"rpcql decode error: {msg}\"),\n        \
}\n    \
}\n\
}\n\n\
impl std::error::Error for Error {}\n\n\
impl From<rpcql_sqlite::SqliteError> for Error {\n    \
fn from(e: rpcql_sqlite::SqliteError) -> Self {\n        \
Self::Sqlite(e)\n    \
}\n\
}\n\n",
    );

    let _ = writeln!(
        out,
        "#[allow(dead_code, clippy::all)]\n\
pub struct {client_name}<'a> {{\n    \
module: rpcql_core::CompiledModule,\n    \
runner: rpcql_sqlite::SqliteRunner<'a>,\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
impl<'a> {client_name}<'a> {{\n    \
pub fn new(conn: &'a rusqlite::Connection) -> Result<Self, Error> {{\n        \
let module: rpcql_core::CompiledModule = serde_json::from_str(__RPCQL_MODULE_JSON)\n            \
.map_err(|e| Error::Module(e.to_string()))?;\n        \
Ok(Self::from_module(conn, module))\n    \
}}\n\n    \
pub fn from_module(\n        \
conn: &'a rusqlite::Connection,\n        \
module: rpcql_core::CompiledModule,\n    \
) -> Self {{\n        \
Self {{\n            \
module,\n            \
runner: rpcql_sqlite::SqliteRunner::new(conn),\n        \
}}\n    \
}}\n\n    \
pub fn with_budgets(mut self, budgets: rpcql_interp::Budgets) -> Self {{\n        \
self.runner = self.runner.with_budgets(budgets);\n        \
self\n    \
}}\n\n    \
pub fn verify_schema(&self) -> Result<(), Error> {{\n        \
self.runner.verify_schema(&self.module)?;\n        \
Ok(())\n    \
}}\n"
    );

    let blob_is_vec_u8 = ctx
        .config
        .rust_sqlite_scalar("blob")
        .is_ok_and(|t| matches!(t, "Vec<u8>" | "std::vec::Vec<u8>"));
    let mut has_blob_value_queries = false;

    let empty_tp = HashMap::new();
    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "    ");
        let mut params_sig = Vec::with_capacity(q.params.len() + 1);
        params_sig.push("&self".to_string());
        for p in &q.params {
            let ty_str = format_rust_type(&p.ty, false, ctx)?;
            params_sig.push(format!("{}: {ty_str}", rust_ident(&p.name)));
        }
        if let Some(rt) = &q.return_type {
            let ret_ty = format_rust_type(rt, false, ctx)?;
            let needs_blob_norm =
                blob_is_vec_u8 && type_contains_scalar(rt, "blob", ctx.all_interface);
            has_blob_value_queries |= needs_blob_norm;
            let _ = writeln!(
                out,
                "    pub fn {}({}) -> Result<{ret_ty}, Error> {{",
                rust_ident(&q.name),
                params_sig.join(", ")
            );
            out.push_str("        let __args = vec![\n");
            for p in &q.params {
                let pname = rust_ident(&p.name);
                let expr = encode_expr(&p.ty, &format!("&{pname}"), "&self.module", &empty_tp)?;
                let _ = writeln!(out, "            {expr},");
            }
            out.push_str("        ];\n");
            if needs_blob_norm {
                let _ = writeln!(
                    out,
                    "        let mut __val = self.runner.execute_value(&self.module, {:?}, __args)?;\n        \
__rpcql_normalize_sqlite_query_json(&self.module, {:?}, &mut __val)?;\n        \
serde_json::from_value::<{ret_ty}>(__val).map_err(|e| Error::Decode(e.to_string()))\n    \
}}\n",
                    q.runtime_name(),
                    q.runtime_name()
                );
            } else {
                let _ = writeln!(
                    out,
                    "        let __val = self.runner.execute_value(&self.module, {:?}, __args)?;\n        \
serde_json::from_value::<{ret_ty}>(__val).map_err(|e| Error::Decode(e.to_string()))\n    \
}}\n",
                    q.runtime_name()
                );
            }
            continue;
        }
        let row_name = row_struct_name(&q.name);
        let _ = writeln!(
            out,
            "    pub fn {}({}) -> Result<Vec<{row_name}>, Error> {{",
            rust_ident(&q.name),
            params_sig.join(", ")
        );
        out.push_str("        let __args = vec![\n");
        for p in &q.params {
            let pname = rust_ident(&p.name);
            let expr = encode_expr(&p.ty, &format!("&{pname}"), "&self.module", &empty_tp)?;
            let _ = writeln!(out, "            {expr},");
        }
        out.push_str("        ];\n");
        let _ = writeln!(
            out,
            "        let __rows = self.runner.execute(&self.module, {:?}, __args)?;\n        \
let mut __out = Vec::with_capacity(__rows.len());\n        \
for __row in __rows {{\n            \
__out.push({row_name} {{",
            q.runtime_name()
        );
        for (cname, cty) in &q.returns.fields {
            let dec = decode_row_col(cname, cty)?;
            let _ = writeln!(out, "                {}: {dec},", rust_ident(cname));
        }
        out.push_str(
            "            });\n        \
}\n        \
Ok(__out)\n    \
}\n\n",
        );
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "    ");
        let mut params_sig = Vec::with_capacity(m.params.len() + 1);
        params_sig.push("&self".to_string());
        for p in &m.params {
            let ty_str = format_rust_type(&p.ty, false, ctx)?;
            params_sig.push(format!("{}: {ty_str}", rust_ident(&p.name)));
        }
        match &m.returns {
            InterfaceModReturn::Count => {
                let _ = writeln!(
                    out,
                    "    pub fn {}({}) -> Result<i64, Error> {{",
                    rust_ident(&m.name),
                    params_sig.join(", ")
                );
                out.push_str("        let __args = vec![\n");
                for p in &m.params {
                    let pname = rust_ident(&p.name);
                    let expr = encode_expr(&p.ty, &format!("&{pname}"), "&self.module", &empty_tp)?;
                    let _ = writeln!(out, "            {expr},");
                }
                let _ = writeln!(
                    out,
                    "        ];\n        Ok(self.runner.execute_mod_count(&self.module, {:?}, __args)?)\n    }}\n",
                    m.runtime_name()
                );
            }
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                let row_name = row_struct_name(&m.name);
                let ret_ty = match cardinality {
                    RowCardinality::Many => format!("Vec<{row_name}>"),
                    RowCardinality::Optional => format!("Option<{row_name}>"),
                    RowCardinality::One => row_name.clone(),
                };
                let _ = writeln!(
                    out,
                    "    pub fn {}({}) -> Result<{ret_ty}, Error> {{",
                    rust_ident(&m.name),
                    params_sig.join(", ")
                );
                out.push_str("        let __args = vec![\n");
                for p in &m.params {
                    let pname = rust_ident(&p.name);
                    let expr = encode_expr(&p.ty, &format!("&{pname}"), "&self.module", &empty_tp)?;
                    let _ = writeln!(out, "            {expr},");
                }
                out.push_str("        ];\n");
                let _ = writeln!(
                    out,
                    "        let __rows = self.runner.execute_mod_rows(&self.module, {:?}, __args)?;\n        \
let mut __out = Vec::with_capacity(__rows.len());\n        \
for __row in __rows {{\n            \
__out.push({row_name} {{",
                    m.runtime_name()
                );
                for (cname, cty) in fields {
                    let dec = decode_row_col(cname, cty)?;
                    let _ = writeln!(out, "                {}: {dec},", rust_ident(cname));
                }
                out.push_str(
                    "            });\n        \
}\n",
                );
                match cardinality {
                    RowCardinality::Many => {
                        out.push_str("        Ok(__out)\n    }\n\n");
                    }
                    RowCardinality::Optional => {
                        out.push_str("        Ok(__out.into_iter().next())\n    }\n\n");
                    }
                    RowCardinality::One => {
                        let _ = writeln!(
                            out,
                            "        if __out.len() != 1 {{\n            \
return Err(Error::Decode(format!(\n                \
\"rpcql modify `{{}}`: `one()` expected exactly 1 row, got {{}}\",\n                \
{:?},\n                \
__out.len()\n            \
)));\n        \
}}\n        \
Ok(__out.into_iter().next().unwrap())\n    \
}}\n",
                            m.name
                        );
                    }
                }
            }
        }
    }
    out.push_str("}\n\n");

    for s in &ctx.all_interface.structs {
        if s.output_only {
            continue;
        }
        let qual_ty = qualify_type_path(&s.module, &s.name, ctx.current_module);
        let (tp_map, generics, fn_args) = encoder_sig(&qual_ty, &s.type_params);
        let mod_match = module_match_expr("s", &s.module);
        let disp_name = display_qualified_name(&s.module, &s.name);
        let _ = writeln!(
            out,
            "#[allow(dead_code, non_snake_case, clippy::all)]\n\
fn {}{generics}({}) -> Result<rpcql_interp::Value<rpcql_sqlite::SqliteScalar>, Error> {{\n    \
let __struct_id = __module.structs.iter().find(|s| {mod_match} && s.name == {:?}).map(|s| s.id)\n        \
.ok_or_else(|| Error::Module(\"missing struct `{}` in module\".to_string()))?;\n    \
let mut __fields = std::collections::BTreeMap::new();",
            struct_fn_name(&s.module, &s.name),
            fn_args.join(", "),
            s.name,
            disp_name
        );
        for f in &s.fields {
            let fname = rust_ident(&f.name);
            let boxed = graph.needs_box(&s.module, &s.name, &f.ty);
            let expr = encode_ref_expr(&f.ty, &format!("&__val.{fname}"), boxed, "__module", &tp_map)?;
            let _ = writeln!(out, "    __fields.insert({:?}.to_string(), {expr});", f.name);
        }
        out.push_str(
            "    Ok(rpcql_interp::Value::Struct { struct_id: __struct_id, fields: __fields })\n\
}\n\n",
        );
    }

    for e in &ctx.all_interface.enums {
        if e.output_only {
            continue;
        }
        let qual_ty = qualify_type_path(&e.module, &e.name, ctx.current_module);
        let (tp_map, generics, fn_args) = encoder_sig(&qual_ty, &e.type_params);
        let mod_match = module_match_expr("e", &e.module);
        let disp_name = display_qualified_name(&e.module, &e.name);
        let _ = writeln!(
            out,
            "#[allow(dead_code, non_snake_case, clippy::all)]\n\
fn {}{generics}({}) -> Result<rpcql_interp::Value<rpcql_sqlite::SqliteScalar>, Error> {{\n    \
let __enum_id = __module.enums.iter().find(|e| {mod_match} && e.name == {:?}).map(|e| e.id)\n        \
.ok_or_else(|| Error::Module(\"missing enum `{}` in module\".to_string()))?;\n    \
match __val {{",
            enum_fn_name(&e.module, &e.name),
            fn_args.join(", "),
            e.name,
            disp_name
        );
        for v in &e.variants {
            let vname = rust_ident(&v.name);
            match &v.kind {
                InterfaceVariantKind::Unit => {
                    let _ = writeln!(
                        out,
                        "        {qual_ty}::{vname} => Ok(rpcql_interp::Value::Enum {{ enum_id: __enum_id, variant: {:?}.to_string(), payload: rpcql_interp::EnumPayload::Unit }}),",
                        v.name
                    );
                }
                InterfaceVariantKind::Tuple { fields } => {
                    let binds: Vec<String> = (0..fields.len()).map(|i| format!("__v{i}")).collect();
                    let mut elems = Vec::with_capacity(fields.len());
                    for (i, fty) in fields.iter().enumerate() {
                        let boxed = graph.needs_box(&e.module, &e.name, fty);
                        elems.push(encode_ref_expr(fty, &binds[i], boxed, "__module", &tp_map)?);
                    }
                    let _ = writeln!(
                        out,
                        "        {qual_ty}::{vname}({}) => Ok(rpcql_interp::Value::Enum {{ enum_id: __enum_id, variant: {:?}.to_string(), payload: rpcql_interp::EnumPayload::Tuple(vec![{}]) }}),",
                        binds.join(", "),
                        v.name,
                        elems.join(", ")
                    );
                }
                InterfaceVariantKind::Struct { fields } => {
                    let binds: Vec<String> = fields.iter().map(|f| rust_ident(&f.name)).collect();
                    let _ = writeln!(
                        out,
                        "        {qual_ty}::{vname} {{ {} }} => {{\n            let mut __fields = std::collections::BTreeMap::new();",
                        binds.join(", ")
                    );
                    for f in fields {
                        let fname = rust_ident(&f.name);
                        let boxed = graph.needs_box(&e.module, &e.name, &f.ty);
                        let expr = encode_ref_expr(&f.ty, &fname, boxed, "__module", &tp_map)?;
                        let _ = writeln!(
                            out,
                            "            __fields.insert({:?}.to_string(), {expr});",
                            f.name
                        );
                    }
                    let _ = writeln!(
                        out,
                        "            Ok(rpcql_interp::Value::Enum {{ enum_id: __enum_id, variant: {:?}.to_string(), payload: rpcql_interp::EnumPayload::Struct(__fields) }})\n        }}",
                        v.name
                    );
                }
            }
        }
        out.push_str("    }\n}\n\n");
    }

    if has_blob_value_queries {
        emit_blob_normalizer(out);
    }

    Ok(())
}

fn encoder_sig(
    qual_ty: &str,
    type_params: &[String],
) -> (HashMap<String, String>, String, Vec<String>) {
    let mut tp_map = HashMap::new();
    let mut gen_params = Vec::new();
    let mut args = vec![
        "__module: &rpcql_core::CompiledModule".to_string(),
        format!("__val: &{qual_ty}{}", fmt_type_params(type_params)),
    ];
    for (i, tp) in type_params.iter().enumerate() {
        let fn_t = format!("__F{i}");
        let fn_v = format!("__f{i}");
        let tp_id = rust_ident(tp);
        gen_params.push(tp_id.clone());
        gen_params.push(format!(
            "{fn_t}: Fn(&rpcql_core::CompiledModule, &{tp_id}) -> Result<rpcql_interp::Value<rpcql_sqlite::SqliteScalar>, Error>"
        ));
        args.push(format!("{fn_v}: &{fn_t}"));
        tp_map.insert(tp.clone(), fn_v);
    }
    let generics = if gen_params.is_empty() {
        String::new()
    } else {
        format!("<{}>", gen_params.join(", "))
    };
    (tp_map, generics, args)
}

fn encode_ref_expr(
    ty: &InterfaceType,
    ref_expr: &str,
    boxed: bool,
    module_expr: &str,
    tp_map: &HashMap<String, String>,
) -> Result<String, String> {
    if !boxed {
        return encode_expr(ty, ref_expr, module_expr, tp_map);
    }
    match ty {
        InterfaceType::Maybe { inner } => {
            let inner_code = encode_ref_expr(inner, "__b", true, module_expr, tp_map)?;
            Ok(format!(
                "match {ref_expr} {{ Some(__b) => {inner_code}, None => rpcql_interp::Value::Unknown }}"
            ))
        }
        other => encode_expr(other, &format!("({ref_expr}).as_ref()"), module_expr, tp_map),
    }
}

fn encode_expr(
    ty: &InterfaceType,
    ref_expr: &str,
    module_expr: &str,
    tp_map: &HashMap<String, String>,
) -> Result<String, String> {
    match ty {
        InterfaceType::Maybe { inner } => {
            let inner_code = encode_expr(inner, "__inner", module_expr, tp_map)?;
            Ok(format!(
                "match {ref_expr} {{ Some(__inner) => {inner_code}, None => rpcql_interp::Value::Unknown }}"
            ))
        }
        InterfaceType::List { inner } => {
            let inner_code = encode_expr(inner, "__it", module_expr, tp_map)?;
            Ok(format!(
                "rpcql_interp::Value::List(({ref_expr}).iter().map(|__it| Ok({inner_code})).collect::<Result<Vec<_>, Error>>()?)"
            ))
        }
        InterfaceType::Unit => Ok("rpcql_interp::Value::Unit".to_string()),
        InterfaceType::Tuple { items } => {
            let mut parts = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                parts.push(encode_expr(
                    it,
                    &format!("&({ref_expr}).{i}"),
                    module_expr,
                    tp_map,
                )?);
            }
            Ok(format!(
                "rpcql_interp::Value::Tuple(vec![{}])",
                parts.join(", ")
            ))
        }
        InterfaceType::Scalar { name } => match name.as_str() {
            "bool" => Ok(format!(
                "rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::Bool((*({ref_expr})).into()))"
            )),
            "int" => Ok(format!(
                "rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::Int((*({ref_expr})).into()))"
            )),
            "real" => Ok(format!(
                "rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::Real((*({ref_expr})).into()))"
            )),
            "text" => Ok(format!(
                "rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::Text(({ref_expr}).clone().into()))"
            )),
            "blob" => Ok(format!(
                "rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::Blob(({ref_expr}).clone().into()))"
            )),
            other => Err(format!("unsupported SQLite scalar `{other}`")),
        },
        InterfaceType::Struct { module, name, args } => {
            let mut call_args = vec![module_expr.to_string(), ref_expr.to_string()];
            for a in args {
                let body = encode_expr(a, "__a", "__m", tp_map)?;
                call_args.push(format!("&|__m, __a| Ok({body})"));
            }
            Ok(format!(
                "{}({})?",
                struct_fn_name(module, name),
                call_args.join(", ")
            ))
        }
        InterfaceType::Enum { module, name, args } => {
            let mut call_args = vec![module_expr.to_string(), ref_expr.to_string()];
            for a in args {
                let body = encode_expr(a, "__a", "__m", tp_map)?;
                call_args.push(format!("&|__m, __a| Ok({body})"));
            }
            Ok(format!(
                "{}({})?",
                enum_fn_name(module, name),
                call_args.join(", ")
            ))
        }
        InterfaceType::TypeParam { name } => {
            let fn_v = tp_map
                .get(name)
                .ok_or_else(|| format!("unbound type parameter `{name}`"))?;
            Ok(format!("{fn_v}({module_expr}, {ref_expr})?"))
        }
        InterfaceType::Record { .. } | InterfaceType::Rel { .. } => Err(
            "composite/single-row relation types must be normalized before Rust code generation"
                .to_string(),
        ),
    }
}

fn decode_row_col(col: &str, ty: &InterfaceType) -> Result<String, String> {
    let base = ty.unwrap_maybe();
    let InterfaceType::Scalar { name } = base else {
        return Err(format!("expected scalar return column `{col}`, found {base:?}"));
    };
    let (variant_pat, variant_val) = match name.as_str() {
        "bool" => ("Bool(__v)", "(*__v).into()"),
        "int" => ("Int(__v)", "(*__v).into()"),
        "real" => ("Real(__v)", "(*__v).into()"),
        "text" => ("Text(__v)", "__v.clone().into()"),
        "blob" => ("Blob(__v)", "__v.clone().into()"),
        other => return Err(format!("unsupported SQLite scalar `{other}`")),
    };
    if ty.is_maybe() {
        Ok(format!(
            "match __row.get({col:?}) {{ Some(rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::{variant_pat})) => Some({variant_val}), Some(rpcql_interp::Value::Unknown) | None => None, other => return Err(Error::Decode(format!(\"unexpected value for `{col}`: {{other:?}}\"))) }}"
        ))
    } else {
        Ok(format!(
            "match __row.get({col:?}) {{ Some(rpcql_interp::Value::Scalar(rpcql_sqlite::SqliteScalar::{variant_pat})) => {variant_val}, other => return Err(Error::Decode(format!(\"unexpected value for `{col}`: {{other:?}}\"))) }}"
        ))
    }
}

fn module_match_expr(var: &str, module: &[String]) -> String {
    if module.is_empty() {
        format!("{var}.module.is_empty()")
    } else {
        let elems: Vec<String> = module.iter().map(|m| format!("{m:?}")).collect();
        format!("{var}.module == [{}]", elems.join(", "))
    }
}

fn display_qualified_name(module: &[String], name: &str) -> String {
    if module.is_empty() {
        name.to_string()
    } else {
        format!("{}::{name}", module.join("::"))
    }
}

fn emit_blob_normalizer(out: &mut String) {
    out.push_str(
        "#[allow(dead_code, clippy::all)]\n\
fn __rpcql_normalize_sqlite_query_json(\n    \
__module: &rpcql_core::CompiledModule,\n    \
__query: &str,\n    \
__val: &mut serde_json::Value,\n\
) -> Result<(), Error> {\n    \
let __ty = &__module\n        \
.queries\n        \
.iter()\n        \
.find(|q| q.name == __query)\n        \
.ok_or_else(|| Error::Module(format!(\"missing query `{__query}` in module\")))?\n        \
.return_type;\n    \
__rpcql_normalize_sqlite_json(__module, __ty, __val)\n\
}\n\n\
#[allow(dead_code, clippy::all)]\n\
fn __rpcql_normalize_sqlite_json(\n    \
__module: &rpcql_core::CompiledModule,\n    \
__ty: &rpcql_core::Type,\n    \
__val: &mut serde_json::Value,\n\
) -> Result<(), Error> {\n    \
if __val.is_null() {\n        \
return Ok(());\n    \
}\n    \
match __ty {\n        \
rpcql_core::Type::Maybe(__inner)\n        \
| rpcql_core::Type::Ptr(__inner)\n        \
| rpcql_core::Type::First(__inner)\n        \
| rpcql_core::Type::One(__inner) => __rpcql_normalize_sqlite_json(__module, __inner, __val)?,\n        \
rpcql_core::Type::List(__inner) | rpcql_core::Type::Rel(__inner) => {\n            \
if let Some(__arr) = __val.as_array_mut() {\n                \
for __it in __arr {\n                    \
__rpcql_normalize_sqlite_json(__module, __inner, __it)?;\n                \
}\n            \
}\n        \
}\n        \
rpcql_core::Type::Tuple(__ts) => {\n            \
if let Some(__arr) = __val.as_array_mut() {\n                \
for (__t, __it) in __ts.iter().zip(__arr.iter_mut()) {\n                    \
__rpcql_normalize_sqlite_json(__module, __t, __it)?;\n                \
}\n            \
}\n        \
}\n        \
rpcql_core::Type::Record(__rec) => {\n            \
if let Some(__obj) = __val.as_object_mut() {\n                \
for (__k, __fty) in &__rec.fields {\n                    \
if let Some(__fv) = __obj.get_mut(__k) {\n                        \
__rpcql_normalize_sqlite_json(__module, __fty, __fv)?;\n                    \
}\n                \
}\n            \
}\n        \
}\n        \
rpcql_core::Type::Struct { id, args, .. } => {\n            \
if let Some(__obj) = __val.as_object_mut() {\n                \
if let Some(__def) = __module.structs.iter().find(|s| s.id == *id) {\n                    \
for __f in &__def.fields {\n                        \
if let Some(__fv) = __obj.get_mut(&__f.name) {\n                            \
let __fty = __f.ty.substitute(args);\n                            \
__rpcql_normalize_sqlite_json(__module, &__fty, __fv)?;\n                        \
}\n                    \
}\n                \
}\n            \
}\n        \
}\n        \
rpcql_core::Type::Enum { id, args, .. } => {\n            \
if let Some(__obj) = __val.as_object_mut() {\n                \
if __obj.len() == 1 {\n                    \
if let Some((__vname, __payload)) = __obj.iter_mut().next() {\n                        \
if let Some(__def) = __module.enums.iter().find(|e| e.id == *id) {\n                            \
if let Some(__var) = __def.variants.iter().find(|v| v.name == *__vname) {\n                                \
match &__var.kind {\n                                    \
rpcql_core::EnumVariantKind::Unit => {}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) if __ts.len() == 1 => {\n                                        \
let __t = __ts[0].substitute(args);\n                                        \
__rpcql_normalize_sqlite_json(__module, &__t, __payload)?;\n                                    \
}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) => {\n                                        \
if let Some(__arr) = __payload.as_array_mut() {\n                                            \
for (__t, __it) in __ts.iter().zip(__arr.iter_mut()) {\n                                                \
let __st = __t.substitute(args);\n                                                \
__rpcql_normalize_sqlite_json(__module, &__st, __it)?;\n                                            \
}\n                                        \
}\n                                    \
}\n                                    \
rpcql_core::EnumVariantKind::Struct(__fs) => {\n                                        \
if let Some(__fobj) = __payload.as_object_mut() {\n                                            \
for __f in __fs {\n                                                \
if let Some(__fv) = __fobj.get_mut(&__f.name) {\n                                                    \
let __fty = __f.ty.substitute(args);\n                                                    \
__rpcql_normalize_sqlite_json(__module, &__fty, __fv)?;\n                                                \
}\n                                            \
}\n                                        \
}\n                                    \
}\n                                \
}\n                            \
}\n                        \
}\n                    \
}\n                \
}\n            \
}\n        \
}\n        \
rpcql_core::Type::Scalar(__s) if __s.as_str() == \"blob\" => {\n            \
if let Some(__raw) = __val.as_str() {\n                \
let __bytes = __rpcql_decode_base64(__raw).map_err(Error::Decode)?;\n                \
*__val = serde_json::Value::Array(\n                    \
__bytes.into_iter().map(|b| serde_json::Value::Number(b.into())).collect(),\n                \
);\n            \
}\n        \
}\n        \
_ => {}\n    \
}\n    \
Ok(())\n\
}\n\n",
    );
    emit_base64_decoder(out);
}

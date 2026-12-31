use super::{
    emit_base64_decoder, emit_doc, format_rust_type, make_raw_string_literal, row_struct_name,
    rust_ident, type_contains_scalar,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceModReturn, InterfaceType};
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    skip_module_json_const: bool,
) -> Result<(), String> {
    if ctx.driver != "rpcql-mysql" {
        return Err(format!(
            "unsupported MySQL driver `{}` (expected `rpcql-mysql`)",
            ctx.driver
        ));
    }
    for m in &ctx.interface.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            return Err(format!(
                "modify `{}` uses `.returning(...)`, but MySQL does not support INSERT/UPDATE ... RETURNING",
                m.name
            ));
        }
    }

    if !skip_module_json_const {
        if let Some(expr) = ctx.shared_module_expr {
            let _ = writeln!(
                out,
                "#[allow(dead_code)]\nconst __RPCQL_MODULE_JSON: &str = {expr};\n"
            );
        } else {
            let module_json = ctx.module_json.ok_or_else(|| {
                "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                    .to_string()
            })?;
            let raw_lit = make_raw_string_literal(module_json);
            let _ = writeln!(
                out,
                "#[allow(dead_code)]\nconst __RPCQL_MODULE_JSON: &str = {raw_lit};\n"
            );
        }
    }

    out.push_str(concat!(
        "/// Minimal executor abstraction over any MySQL / MariaDB connection or transaction.\n",
        "///\n",
        "/// `query` must return columns in the exact positional order selected by `sql`.\n",
        "#[allow(dead_code, clippy::all)]\n",
        "pub trait MysqlExecutor {\n",
        "    type Error;\n",
        "\n",
        "    fn query(\n",
        "        &mut self,\n",
        "        sql: &str,\n",
        "        params: &[Option<rpcql_mysql::MysqlScalar>],\n",
        "    ) -> Result<Vec<Vec<Option<rpcql_mysql::MysqlScalar>>>, Self::Error>;\n",
        "\n",
        "    fn execute(\n",
        "        &mut self,\n",
        "        sql: &str,\n",
        "        params: &[Option<rpcql_mysql::MysqlScalar>],\n",
        "    ) -> Result<u64, Self::Error>;\n",
        "}\n",
        "\n",
        "#[allow(dead_code, clippy::all)]\n",
        "#[derive(Debug)]\n",
        "pub enum Error<E> {\n",
        "    Module(String),\n",
        "    Mysql(rpcql_mysql::MysqlError),\n",
        "    Encode(String),\n",
        "    Exec(E),\n",
        "    Decode(String),\n",
        "}\n",
        "\n",
        "impl<E: std::fmt::Display> std::fmt::Display for Error<E> {\n",
        "    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n",
        "        match self {\n",
        "            Self::Module(msg) => write!(f, \"rpcql module error: {msg}\"),\n",
        "            Self::Mysql(err) => write!(f, \"{err}\"),\n",
        "            Self::Encode(msg) => write!(f, \"rpcql encode error: {msg}\"),\n",
        "            Self::Exec(err) => write!(f, \"{err}\"),\n",
        "            Self::Decode(msg) => write!(f, \"rpcql decode error: {msg}\"),\n",
        "        }\n",
        "    }\n",
        "}\n",
        "\n",
        "impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for Error<E> {}\n",
        "\n",
        "impl<E> From<rpcql_mysql::MysqlError> for Error<E> {\n",
        "    fn from(err: rpcql_mysql::MysqlError) -> Self {\n",
        "        Self::Mysql(err)\n",
        "    }\n",
        "}\n",
        "\n",
    ));

    let _ = writeln!(
        out,
        concat!(
            "#[allow(dead_code, clippy::all)]\n",
            "pub struct {client_name}<'a, E> {{\n",
            "    module: rpcql_core::CompiledModule,\n",
            "    planner: rpcql_mysql::MysqlPlanner,\n",
            "    exec: &'a mut E,\n",
            "}}\n",
            "\n",
            "#[allow(dead_code, unused_variables, clippy::all)]\n",
            "impl<'a, E: MysqlExecutor> {client_name}<'a, E> {{\n",
            "    pub fn new(exec: &'a mut E) -> Result<Self, Error<E::Error>> {{\n",
            "        let module: rpcql_core::CompiledModule = serde_json::from_str(__RPCQL_MODULE_JSON)\n",
            "            .map_err(|err| Error::Module(err.to_string()))?;\n",
            "        Ok(Self::from_module(exec, module))\n",
            "    }}\n",
            "\n",
            "    pub fn from_module(\n",
            "        exec: &'a mut E,\n",
            "        module: rpcql_core::CompiledModule,\n",
            "    ) -> Self {{\n",
            "        Self {{\n",
            "            module,\n",
            "            planner: rpcql_mysql::MysqlPlanner::new(),\n",
            "            exec,\n",
            "        }}\n",
            "    }}\n",
            "\n",
            "    pub fn with_budgets(mut self, budgets: rpcql_interp::Budgets) -> Self {{\n",
            "        self.planner = self.planner.with_budgets(budgets);\n",
            "        self\n",
            "    }}\n",
            "\n",
            "    pub fn introspect_sql() -> &'static str {{\n",
            "        rpcql_mysql::MYSQL_INTROSPECT_SQL\n",
            "    }}\n",
            "\n",
            "    pub fn verify_schema(\n",
            "        &self,\n",
            "        columns: &[rpcql_mysql::MysqlColumnInfo],\n",
            "    ) -> Result<(), Error<E::Error>> {{\n",
            "        rpcql_mysql::verify_module_mysql_schema(&self.module, columns)\n",
            "            .map_err(|mut err| {{\n",
            "                rpcql_mysql::attach_full_schema_hint(&mut err, &self.module.schema, columns);\n",
            "                Error::Mysql(rpcql_mysql::MysqlError::Schema(err))\n",
            "            }})?;\n",
            "        Ok(())\n",
            "    }}\n",
        ),
        client_name = client_name
    );

    let mut has_value_queries = false;
    let blob_is_vec_u8 = matches!(
        ctx.config.rust_mysql_scalar(&ctx.interface.dialect, "blob"),
        "Vec<u8>" | "std::vec::Vec<u8>"
    );
    let json_is_string = matches!(
        ctx.config.rust_mysql_scalar(&ctx.interface.dialect, "json"),
        "String" | "std::string::String"
    );
    let mut needs_blob_norm = false;
    let mut needs_json_norm = false;

    for q in &ctx.interface.queries {
        out.push('\n');
        emit_doc(out, q.doc.as_deref(), "    ");
        let mut params_sig = Vec::with_capacity(q.params.len() + 1);
        params_sig.push("&mut self".to_string());
        for p in &q.params {
            let ty_str = format_rust_type(&p.ty, false, ctx)?;
            params_sig.push(format!("{}: {ty_str}", rust_ident(&p.name)));
        }
        if let Some(rt) = &q.return_type {
            has_value_queries = true;
            if blob_is_vec_u8 && type_contains_scalar(rt, "blob", ctx.all_interface) {
                needs_blob_norm = true;
            }
            if json_is_string && type_contains_scalar(rt, "json", ctx.all_interface) {
                needs_json_norm = true;
            }
            let ret_ty = format_rust_type(rt, false, ctx)?;
            let _ = writeln!(
                out,
                "    pub fn {}({}) -> Result<{ret_ty}, Error<E::Error>> {{",
                rust_ident(&q.name),
                params_sig.join(", ")
            );
            emit_args_json(out, &q.params);
            let rname = q.runtime_name();
            let _ = writeln!(
                out,
                "        let __plan = self.planner.plan_query_value_json(&self.module, {rname:?}, &__args)?;\n        \
let __val = __rpcql_exec_value_plan(&self.module, self.exec, {rname:?}, &__plan)?;\n        \
serde_json::from_value::<{ret_ty}>(__val).map_err(|err| Error::Decode(err.to_string()))\n    \
}}"
            );
            continue;
        }
        let row_name = row_struct_name(&q.name);
        let _ = writeln!(
            out,
            "    pub fn {}({}) -> Result<Vec<{row_name}>, Error<E::Error>> {{",
            rust_ident(&q.name),
            params_sig.join(", ")
        );
        emit_args_json(out, &q.params);
        let _ = writeln!(
            out,
            "        let __plan = self.planner.plan_query_json(&self.module, {:?}, &__args)?;",
            q.runtime_name()
        );
        out.push_str(
            "        let __rows = self.exec.query(&__plan.sql, &__plan.params).map_err(Error::Exec)?;\n",
        );
        out.push_str("        let mut __out = Vec::with_capacity(__rows.len());\n");
        let _ = writeln!(out, "        for __row in __rows {{");
        let _ = writeln!(out, "            __out.push({row_name} {{");
        for (idx, (cname, cty)) in q.returns.fields.iter().enumerate() {
            let dec = decode_row_col(idx, cname, cty)?;
            let _ = writeln!(out, "                {}: {dec},", rust_ident(cname));
        }
        out.push_str("            });\n        }\n        Ok(__out)\n    }\n");
    }

    for m in &ctx.interface.modifications {
        out.push('\n');
        emit_doc(out, m.doc.as_deref(), "    ");
        let mut params_sig = Vec::with_capacity(m.params.len() + 1);
        params_sig.push("&mut self".to_string());
        for p in &m.params {
            let ty_str = format_rust_type(&p.ty, false, ctx)?;
            params_sig.push(format!("{}: {ty_str}", rust_ident(&p.name)));
        }
        let _ = writeln!(
            out,
            "    pub fn {}({}) -> Result<u64, Error<E::Error>> {{",
            rust_ident(&m.name),
            params_sig.join(", ")
        );
        emit_args_json(out, &m.params);
        let _ = writeln!(
            out,
            "        let Some(__plan) = self.planner.plan_mod_json(&self.module, {:?}, &__args)? else {{\n            return Ok(0);\n        }};",
            m.runtime_name()
        );
        out.push_str(
            "        self.exec.execute(&__plan.sql, &__plan.params).map_err(Error::Exec)\n    }\n",
        );
    }

    out.push_str("}\n");
    if has_value_queries {
        emit_value_plan_helpers(out, json_is_string, needs_blob_norm, needs_json_norm);
    }
    Ok(())
}

fn emit_value_plan_helpers(
    out: &mut String,
    json_is_string: bool,
    needs_blob_norm: bool,
    needs_json_norm: bool,
) {
    let needs_norm = needs_blob_norm || needs_json_norm;
    let mut_kw = if needs_norm { "mut " } else { "" };
    let norm_call = if needs_norm {
        "    __rpcql_normalize_mysql_json(__module, __ret_ty, &mut __val)?;\n"
    } else {
        ""
    };
    let json_row_arm = if json_is_string {
        "serde_json::Value::String(__s.clone())"
    } else {
        "serde_json::from_str(__s).unwrap_or_else(|_| serde_json::Value::String(__s.clone()))"
    };

    let _ = write!(
        out,
        "\n#[allow(dead_code, clippy::all)]\n\
fn __rpcql_exec_value_plan<E: MysqlExecutor>(\n    \
__module: &rpcql_core::CompiledModule,\n    \
__exec: &mut E,\n    \
__query: &str,\n    \
__plan: &rpcql_mysql::PlannedQueryValue,\n\
) -> Result<serde_json::Value, Error<E::Error>> {{\n    \
let __ret_ty = &__module\n        \
.queries\n        \
.iter()\n        \
.find(|q| q.name == __query)\n        \
.ok_or_else(|| Error::Module(format!(\"missing query `{{__query}}` in module\")))?\n        \
.return_type;\n    \
let mut __row_results = Vec::with_capacity(__plan.queries.len());\n    \
if !__plan.queries.is_empty() {{\n        \
let mut __slot_schemas: Vec<Option<std::collections::BTreeMap<String, rpcql_core::Type>>> =\n            \
vec![None; __plan.queries.len()];\n        \
__rpcql_collect_slot_schemas(__module, __ret_ty, &__plan.template, &mut __slot_schemas);\n        \
for (__idx, __slot) in __plan.queries.iter().enumerate() {{\n            \
let __cols = __slot_schemas\n                \
.get(__idx)\n                \
.and_then(|s| s.as_ref())\n                \
.ok_or_else(|| Error::Decode(format!(\"missing schema for query slot {{__idx}} in `{{__query}}`\")))?;\n            \
let __rows = __exec.query(&__slot.sql.sql, &__slot.sql.params).map_err(Error::Exec)?;\n            \
let mut __json_rows = Vec::with_capacity(__rows.len());\n            \
for __row in __rows {{\n                \
let mut __obj = serde_json::Map::with_capacity(__cols.len());\n                \
for (__col_idx, (__cname, __cty)) in __cols.iter().enumerate() {{\n                    \
let __cell = __row.get(__col_idx).ok_or_else(|| {{\n                        \
Error::Decode(format!(\"missing column `{{__cname}}` at index {{__col_idx}} in `{{__query}}`\"))\n                    \
}})?;\n                    \
let __jv = match __cell {{\n                        \
None => serde_json::Value::Null,\n                        \
Some(__scalar) => __rpcql_mysql_scalar_to_json(__cname, __cty, __scalar)?,\n                    \
}};\n                    \
__obj.insert(__cname.clone(), __jv);\n                \
}}\n                \
__json_rows.push(serde_json::Value::Object(__obj));\n            \
}}\n            \
__row_results.push(__json_rows);\n        \
}}\n    \
}}\n    \
let {mut_kw}__val = __plan.materialize(__query, __row_results)?;\n\
{norm_call}    \
Ok(__val)\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
fn __rpcql_collect_slot_schemas(\n    \
__module: &rpcql_core::CompiledModule,\n    \
__ty: &rpcql_core::Type,\n    \
__tpl: &serde_json::Value,\n    \
__out: &mut [Option<std::collections::BTreeMap<String, rpcql_core::Type>>],\n\
) {{\n    \
if let Some(__map) = __tpl.as_object() {{\n        \
if __map.len() == 1 {{\n            \
if let Some(__idx) = __map.get(rpcql_mysql::REL_SLOT_KEY).and_then(|v| v.as_u64()) {{\n                \
let mut __cur = __ty;\n                \
loop {{\n                    \
match __cur {{\n                        \
rpcql_core::Type::Maybe(__inner)\n                        \
| rpcql_core::Type::Ptr(__inner)\n                        \
| rpcql_core::Type::Rel(__inner)\n                        \
| rpcql_core::Type::First(__inner)\n                        \
| rpcql_core::Type::One(__inner) => __cur = __inner,\n                        \
_ => break,\n                    \
}}\n                \
}}\n                \
if let rpcql_core::Type::Record(__rec) = __cur {{\n                    \
if let Some(__slot) = __out.get_mut(__idx as usize) {{\n                        \
*__slot = Some(__rec.fields.clone());\n                    \
}}\n                \
}}\n                \
return;\n            \
}}\n        \
}}\n    \
}}\n    \
if __tpl.is_null() {{\n        \
return;\n    \
}}\n    \
match __ty {{\n        \
rpcql_core::Type::Maybe(__inner) | rpcql_core::Type::Ptr(__inner) => {{\n            \
__rpcql_collect_slot_schemas(__module, __inner, __tpl, __out);\n        \
}}\n        \
rpcql_core::Type::List(__inner) => {{\n            \
if let Some(__arr) = __tpl.as_array() {{\n                \
for __it in __arr {{\n                    \
__rpcql_collect_slot_schemas(__module, __inner, __it, __out);\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Tuple(__ts) => {{\n            \
if let Some(__arr) = __tpl.as_array() {{\n                \
for (__t, __it) in __ts.iter().zip(__arr.iter()) {{\n                    \
__rpcql_collect_slot_schemas(__module, __t, __it, __out);\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Record(__rec) => {{\n            \
if let Some(__obj) = __tpl.as_object() {{\n                \
for (__k, __fty) in &__rec.fields {{\n                    \
if let Some(__fv) = __obj.get(__k) {{\n                        \
__rpcql_collect_slot_schemas(__module, __fty, __fv, __out);\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Struct {{ id, args, .. }} => {{\n            \
if let Some(__obj) = __tpl.as_object() {{\n                \
if let Some(__def) = __module.structs.iter().find(|s| s.id == *id) {{\n                    \
for __f in &__def.fields {{\n                        \
if let Some(__fv) = __obj.get(&__f.name) {{\n                            \
let __fty = __f.ty.substitute(args);\n                            \
__rpcql_collect_slot_schemas(__module, &__fty, __fv, __out);\n                        \
}}\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Enum {{ id, args, .. }} => {{\n            \
if let Some(__obj) = __tpl.as_object() {{\n                \
if __obj.len() == 1 {{\n                    \
if let Some((__vname, __payload)) = __obj.iter().next() {{\n                        \
if let Some(__def) = __module.enums.iter().find(|e| e.id == *id) {{\n                            \
if let Some(__var) = __def.variants.iter().find(|v| v.name == *__vname) {{\n                                \
match &__var.kind {{\n                                    \
rpcql_core::EnumVariantKind::Unit => {{}}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) if __ts.len() == 1 => {{\n                                        \
let __t = __ts[0].substitute(args);\n                                        \
__rpcql_collect_slot_schemas(__module, &__t, __payload, __out);\n                                    \
}}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) => {{\n                                        \
if let Some(__arr) = __payload.as_array() {{\n                                            \
for (__t, __it) in __ts.iter().zip(__arr.iter()) {{\n                                                \
let __st = __t.substitute(args);\n                                                \
__rpcql_collect_slot_schemas(__module, &__st, __it, __out);\n                                            \
}}\n                                        \
}}\n                                    \
}}\n                                    \
rpcql_core::EnumVariantKind::Struct(__fs) => {{\n                                        \
if let Some(__fobj) = __payload.as_object() {{\n                                            \
for __f in __fs {{\n                                                \
if let Some(__fv) = __fobj.get(&__f.name) {{\n                                                    \
let __fty = __f.ty.substitute(args);\n                                                    \
__rpcql_collect_slot_schemas(__module, &__fty, __fv, __out);\n                                                \
}}\n                                            \
}}\n                                        \
}}\n                                    \
}}\n                                \
}}\n                            \
}}\n                        \
}}\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n        \
_ => {{}}\n    \
}}\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
fn __rpcql_mysql_scalar_to_json<E>(\n    \
__col: &str,\n    \
__ty: &rpcql_core::Type,\n    \
__scalar: &rpcql_mysql::MysqlScalar,\n\
) -> Result<serde_json::Value, Error<E>> {{\n    \
let __name = match __ty.unwrap_maybe() {{\n        \
rpcql_core::Type::Scalar(__s) => __s.as_str(),\n        \
__other => return Err(Error::Decode(format!(\"expected scalar column `{{__col}}`, found {{__other:?}}\"))),\n    \
}};\n    \
let __jv = match (__name, __scalar) {{\n        \
(\"bool\", rpcql_mysql::MysqlScalar::Bool(__v)) => serde_json::Value::Bool(*__v),\n        \
(\"bool\", rpcql_mysql::MysqlScalar::Int(__v)) => serde_json::Value::Bool(*__v != 0),\n        \
(\"int\", rpcql_mysql::MysqlScalar::Int(__v)) => serde_json::Value::Number((*__v).into()),\n        \
(\"float8\", rpcql_mysql::MysqlScalar::Float8(__v)) => serde_json::Number::from_f64(*__v)\n            \
.map(serde_json::Value::Number)\n            \
.unwrap_or(serde_json::Value::Null),\n        \
(\"float8\", rpcql_mysql::MysqlScalar::Int(__v)) => serde_json::Number::from_f64(*__v as f64)\n            \
.map(serde_json::Value::Number)\n            \
.unwrap_or(serde_json::Value::Null),\n        \
(\"blob\", rpcql_mysql::MysqlScalar::Blob(__v)) => serde_json::Value::Array(\n            \
__v.iter().map(|b| serde_json::Value::Number((*b).into())).collect(),\n        \
),\n        \
(\"numeric\", rpcql_mysql::MysqlScalar::Numeric(__s) | rpcql_mysql::MysqlScalar::Text(__s))\n        \
| (\"datetime\", rpcql_mysql::MysqlScalar::Datetime(__s) | rpcql_mysql::MysqlScalar::Text(__s))\n        \
| (\"timestamp\", rpcql_mysql::MysqlScalar::Timestamp(__s) | rpcql_mysql::MysqlScalar::Text(__s))\n        \
| (\"date\", rpcql_mysql::MysqlScalar::Date(__s) | rpcql_mysql::MysqlScalar::Text(__s))\n        \
| (\"time\", rpcql_mysql::MysqlScalar::Time(__s) | rpcql_mysql::MysqlScalar::Text(__s)) => {{\n            \
serde_json::Value::String(__s.clone())\n        \
}}\n        \
(\"json\", rpcql_mysql::MysqlScalar::Json(__s) | rpcql_mysql::MysqlScalar::Text(__s)) => {{\n            \
{json_row_arm}\n        \
}}\n        \
(_, rpcql_mysql::MysqlScalar::Text(__s)) => serde_json::Value::String(__s.clone()),\n        \
_ => return Err(Error::Decode(format!(\"unexpected value for `{{__col}}`: {{__scalar:?}}\"))),\n    \
}};\n    \
Ok(__jv)\n\
}}\n"
    );

    if needs_norm {
        let blob_arm = if needs_blob_norm {
            "        rpcql_core::Type::Scalar(__s) if __s.as_str() == \"blob\" => {\n            \
if let Some(__raw) = __val.as_str() {\n                \
let __bytes = __rpcql_decode_base64(__raw).map_err(Error::Decode)?;\n                \
*__val = serde_json::Value::Array(\n                    \
__bytes.into_iter().map(|b| serde_json::Value::Number(b.into())).collect(),\n                \
);\n            \
}\n        \
}\n"
        } else {
            ""
        };
        let json_arm = if needs_json_norm {
            "        rpcql_core::Type::Scalar(__s) if __s.as_str() == \"json\" => {\n            \
if !__val.is_string() {\n                \
*__val = serde_json::Value::String(__val.to_string());\n            \
}\n        \
}\n"
        } else {
            ""
        };
        let _ = write!(
            out,
            "\n#[allow(dead_code, clippy::all)]\n\
fn __rpcql_normalize_mysql_json<E>(\n    \
__module: &rpcql_core::CompiledModule,\n    \
__ty: &rpcql_core::Type,\n    \
__val: &mut serde_json::Value,\n\
) -> Result<(), Error<E>> {{\n    \
match __ty {{\n        \
rpcql_core::Type::Maybe(__inner) => {{\n            \
if !__val.is_null() {{\n                \
__rpcql_normalize_mysql_json(__module, __inner, __val)?;\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Ptr(__inner)\n        \
| rpcql_core::Type::First(__inner)\n        \
| rpcql_core::Type::One(__inner) => {{\n            \
if !__val.is_null() {{\n                \
__rpcql_normalize_mysql_json(__module, __inner, __val)?;\n            \
}}\n        \
}}\n        \
rpcql_core::Type::List(__inner) | rpcql_core::Type::Rel(__inner) => {{\n            \
if let Some(__arr) = __val.as_array_mut() {{\n                \
for __it in __arr {{\n                    \
__rpcql_normalize_mysql_json(__module, __inner, __it)?;\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Tuple(__ts) => {{\n            \
if let Some(__arr) = __val.as_array_mut() {{\n                \
for (__t, __it) in __ts.iter().zip(__arr.iter_mut()) {{\n                    \
__rpcql_normalize_mysql_json(__module, __t, __it)?;\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Record(__rec) => {{\n            \
if let Some(__obj) = __val.as_object_mut() {{\n                \
for (__k, __fty) in &__rec.fields {{\n                    \
if let Some(__fv) = __obj.get_mut(__k) {{\n                        \
__rpcql_normalize_mysql_json(__module, __fty, __fv)?;\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Struct {{ id, args, .. }} => {{\n            \
if let Some(__obj) = __val.as_object_mut() {{\n                \
if let Some(__def) = __module.structs.iter().find(|s| s.id == *id) {{\n                    \
for __f in &__def.fields {{\n                        \
if let Some(__fv) = __obj.get_mut(&__f.name) {{\n                            \
let __fty = __f.ty.substitute(args);\n                            \
__rpcql_normalize_mysql_json(__module, &__fty, __fv)?;\n                        \
}}\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n        \
rpcql_core::Type::Enum {{ id, args, .. }} => {{\n            \
if let Some(__obj) = __val.as_object_mut() {{\n                \
if __obj.len() == 1 {{\n                    \
if let Some((__vname, __payload)) = __obj.iter_mut().next() {{\n                        \
if let Some(__def) = __module.enums.iter().find(|e| e.id == *id) {{\n                            \
if let Some(__var) = __def.variants.iter().find(|v| v.name == *__vname) {{\n                                \
match &__var.kind {{\n                                    \
rpcql_core::EnumVariantKind::Unit => {{}}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) if __ts.len() == 1 => {{\n                                        \
let __t = __ts[0].substitute(args);\n                                        \
__rpcql_normalize_mysql_json(__module, &__t, __payload)?;\n                                    \
}}\n                                    \
rpcql_core::EnumVariantKind::Tuple(__ts) => {{\n                                        \
if let Some(__arr) = __payload.as_array_mut() {{\n                                            \
for (__t, __it) in __ts.iter().zip(__arr.iter_mut()) {{\n                                                \
let __st = __t.substitute(args);\n                                                \
__rpcql_normalize_mysql_json(__module, &__st, __it)?;\n                                            \
}}\n                                        \
}}\n                                    \
}}\n                                    \
rpcql_core::EnumVariantKind::Struct(__fs) => {{\n                                        \
if let Some(__fobj) = __payload.as_object_mut() {{\n                                            \
for __f in __fs {{\n                                                \
if let Some(__fv) = __fobj.get_mut(&__f.name) {{\n                                                    \
let __fty = __f.ty.substitute(args);\n                                                    \
__rpcql_normalize_mysql_json(__module, &__fty, __fv)?;\n                                                \
}}\n                                            \
}}\n                                        \
}}\n                                    \
}}\n                                \
}}\n                            \
}}\n                        \
}}\n                    \
}}\n                \
}}\n            \
}}\n        \
}}\n\
{blob_arm}{json_arm}        \
_ => {{}}\n    \
}}\n    \
Ok(())\n\
}}\n"
        );
        if needs_blob_norm {
            out.push('\n');
            emit_base64_decoder(out);
        }
    }
}

fn emit_args_json(out: &mut String, params: &[crate::interface::InterfaceField]) {
    if params.is_empty() {
        out.push_str("        let __args = serde_json::Value::Array(Vec::new());\n");
        return;
    }
    out.push_str("        let __args = serde_json::Value::Array(vec![\n");
    for p in params {
        let pname = rust_ident(&p.name);
        let _ = writeln!(
            out,
            "            serde_json::to_value(&{pname}).map_err(|err| Error::Encode(err.to_string()))?,"
        );
    }
    out.push_str("        ]);\n");
}

fn decode_row_col(idx: usize, col: &str, ty: &InterfaceType) -> Result<String, String> {
    let base = ty.unwrap_maybe();
    let InterfaceType::Scalar { name } = base else {
        return Err(format!("expected scalar return column `{col}`, found {base:?}"));
    };
    let arm = match name.as_str() {
        "bool" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Bool(__v))) => (*__v).into(), ",
            "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => (*__v != 0).into()"
        ),
        "int" => "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => (*__v).into()",
        "float8" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Float8(__v))) => (*__v).into(), ",
            "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => (*__v as f64).into()"
        ),
        "blob" => "Some(Some(rpcql_mysql::MysqlScalar::Blob(__v))) => __v.clone().into()",
        "numeric" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Numeric(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        "datetime" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Datetime(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        "timestamp" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Timestamp(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        "date" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Date(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        "time" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Time(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        "json" => concat!(
            "Some(Some(rpcql_mysql::MysqlScalar::Json(__v))) | ",
            "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()"
        ),
        _ => "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => __v.clone().into()",
    };
    if ty.is_maybe() {
        let wrapped = match name.as_str() {
            "bool" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Bool(__v))) => Some((*__v).into()), ",
                "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => Some((*__v != 0).into())"
            ),
            "int" => "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => Some((*__v).into())",
            "float8" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Float8(__v))) => Some((*__v).into()), ",
                "Some(Some(rpcql_mysql::MysqlScalar::Int(__v))) => Some((*__v as f64).into())"
            ),
            "blob" => "Some(Some(rpcql_mysql::MysqlScalar::Blob(__v))) => Some(__v.clone().into())",
            "numeric" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Numeric(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            "datetime" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Datetime(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            "timestamp" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Timestamp(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            "date" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Date(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            "time" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Time(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            "json" => concat!(
                "Some(Some(rpcql_mysql::MysqlScalar::Json(__v))) | ",
                "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())"
            ),
            _ => "Some(Some(rpcql_mysql::MysqlScalar::Text(__v))) => Some(__v.clone().into())",
        };
        Ok(format!(
            "match __row.get({idx}) {{ {wrapped}, Some(None) => None, other => return Err(Error::Decode(format!(\"unexpected value for `{col}` at column {idx}: {{other:?}}\"))) }}"
        ))
    } else {
        Ok(format!(
            "match __row.get({idx}) {{ {arm}, other => return Err(Error::Decode(format!(\"unexpected value for `{col}` at column {idx}: {{other:?}}\"))) }}"
        ))
    }
}

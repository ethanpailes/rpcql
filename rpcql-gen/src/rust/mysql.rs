use super::{emit_doc, format_rust_type, make_raw_string_literal, row_struct_name, rust_ident};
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

    for q in &ctx.interface.queries {
        out.push('\n');
        emit_doc(out, q.doc.as_deref(), "    ");
        let mut params_sig = Vec::with_capacity(q.params.len() + 1);
        params_sig.push("&mut self".to_string());
        for p in &q.params {
            let ty_str = format_rust_type(&p.ty, false, ctx)?;
            params_sig.push(format!("{}: {ty_str}", rust_ident(&p.name)));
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
    Ok(())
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

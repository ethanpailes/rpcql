use super::{emit_doc, format_rust_type, row_struct_name, rust_ident, type_contains_scalar};
use crate::backend::GenContext;
use crate::interface::{
    InterfaceField, InterfaceModReturn, InterfaceType, InterfaceVariantKind, RowCardinality,
};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PgDriver {
    TokioPostgres,
    Postgres,
    Sqlx,
}

impl PgDriver {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "tokio-postgres" => Ok(Self::TokioPostgres),
            "postgres" => Ok(Self::Postgres),
            "sqlx" => Ok(Self::Sqlx),
            other => Err(format!(
                "unsupported PostgreSQL driver `{other}` (expected `tokio-postgres`, `postgres`, or `sqlx`)"
            )),
        }
    }

    fn crate_ident(self) -> &'static str {
        match self {
            Self::TokioPostgres => "tokio_postgres",
            Self::Postgres => "postgres",
            Self::Sqlx => "sqlx",
        }
    }
}

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
) -> Result<(), String> {
    let driver = PgDriver::parse(ctx.driver)?;
    let krate = driver.crate_ident();

    let has_one_mod = ctx.interface.modifications.iter().any(|m| {
        matches!(
            m.returns,
            InterfaceModReturn::Rows {
                cardinality: RowCardinality::One,
                ..
            }
        )
    });
    let decode_variant = if has_one_mod {
        "    Decode(String),\n"
    } else {
        ""
    };
    let decode_display = if has_one_mod {
        "            Self::Decode(msg) => write!(f, \"rpcql decode error: {msg}\"),\n"
    } else {
        ""
    };

    let _ = writeln!(
        out,
        "#[allow(dead_code, clippy::all)]\n\
#[derive(Debug)]\n\
pub enum Error {{\n    \
Db({krate}::Error),\n    \
Json(serde_json::Error),\n\
{decode_variant}}}\n\n\
impl std::fmt::Display for Error {{\n    \
fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        \
match self {{\n            \
Self::Db(e) => write!(f, \"{{e}}\"),\n            \
Self::Json(e) => write!(f, \"rpcql json error: {{e}}\"),\n\
{decode_display}        }}\n    \
}}\n\
}}\n\n\
impl std::error::Error for Error {{}}\n\n\
impl From<{krate}::Error> for Error {{\n    \
fn from(e: {krate}::Error) -> Self {{\n        \
Self::Db(e)\n    \
}}\n\
}}\n\n\
impl From<serde_json::Error> for Error {{\n    \
fn from(e: serde_json::Error) -> Self {{\n        \
Self::Json(e)\n    \
}}\n\
}}\n"
    );

    match driver {
        PgDriver::TokioPostgres => {
            let _ = writeln!(
                out,
                "#[allow(dead_code, clippy::all)]\n\
pub struct {client_name}<'a, C: tokio_postgres::GenericClient> {{\n    \
client: &'a C,\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
impl<'a, C: tokio_postgres::GenericClient> {client_name}<'a, C> {{\n    \
pub fn new(client: &'a C) -> Self {{\n        \
Self {{ client }}\n    \
}}\n"
            );
        }
        PgDriver::Postgres => {
            let _ = writeln!(
                out,
                "#[allow(dead_code, clippy::all)]\n\
pub struct {client_name}<'a, C: postgres::GenericClient> {{\n    \
client: &'a mut C,\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
impl<'a, C: postgres::GenericClient> {client_name}<'a, C> {{\n    \
pub fn new(client: &'a mut C) -> Self {{\n        \
Self {{ client }}\n    \
}}\n"
            );
        }
        PgDriver::Sqlx => {
            let _ = writeln!(
                out,
                "#[allow(dead_code, clippy::all)]\n\
pub struct {client_name}<'a> {{\n    \
pool: &'a sqlx::PgPool,\n\
}}\n\n\
#[allow(dead_code, clippy::all)]\n\
impl<'a> {client_name}<'a> {{\n    \
pub fn new(pool: &'a sqlx::PgPool) -> Self {{\n        \
Self {{ pool }}\n    \
}}\n"
            );
        }
    }

    let schema_sql = quote_pg_ident(ctx.pg_schema);
    let bytea_is_vec_u8 = matches!(
        ctx.config.rust_pg_scalar("bytea"),
        "Vec<u8>" | "std::vec::Vec<u8>"
    );
    let has_bytea_value_queries = bytea_is_vec_u8
        && ctx.interface.queries.iter().any(|q| {
            q.return_type
                .as_ref()
                .is_some_and(|rt| type_contains_scalar(rt, "bytea", ctx.all_interface))
        });
    let bytea_active = if has_bytea_value_queries {
        collect_bytea_active_types(ctx)
    } else {
        HashSet::new()
    };

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "    ");
        let pg_fn_name = q.pg_fn_name();
        if let Some(rt) = &q.return_type {
            let needs_bytea =
                bytea_is_vec_u8 && type_contains_scalar(rt, "bytea", ctx.all_interface);
            emit_value_method(
                out,
                driver,
                &schema_sql,
                &q.name,
                &pg_fn_name,
                &q.params,
                rt,
                if needs_bytea {
                    Some(&bytea_active)
                } else {
                    None
                },
                ctx,
            )?;
            continue;
        }
        let row_name = row_struct_name(&q.name);
        emit_rows_method(
            out,
            driver,
            &schema_sql,
            &q.name,
            &pg_fn_name,
            &q.params,
            &q.returns.fields,
            &row_name,
            RowCardinality::Many,
            ctx,
        )?;
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "    ");
        let pg_fn_name = m.pg_fn_name();
        match &m.returns {
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                let row_name = row_struct_name(&m.name);
                emit_rows_method(
                    out,
                    driver,
                    &schema_sql,
                    &m.name,
                    &pg_fn_name,
                    &m.params,
                    fields,
                    &row_name,
                    *cardinality,
                    ctx,
                )?;
            }
            InterfaceModReturn::Count => {
                emit_count_method(
                    out,
                    driver,
                    &schema_sql,
                    &m.name,
                    &pg_fn_name,
                    &m.params,
                    ctx,
                )?;
            }
        }
    }

    out.push_str("}\n");
    if has_bytea_value_queries {
        emit_bytea_normalizers(out, ctx, &bytea_active);
    }
    Ok(())
}

fn prepare_params(
    driver: PgDriver,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
) -> Result<(Vec<String>, Vec<String>, Vec<String>, Vec<String>), String> {
    let krate = driver.crate_ident();
    let self_param = match driver {
        PgDriver::Postgres => "&mut self",
        PgDriver::TokioPostgres | PgDriver::Sqlx => "&self",
    };
    let mut sig = vec![self_param.to_string()];
    let mut placeholders = Vec::with_capacity(params.len());
    let mut prep_lines = Vec::new();
    let mut bind_exprs = Vec::new();

    for (i, p) in params.iter().enumerate() {
        let pname = rust_ident(&p.name);
        let ty_str = format_rust_type(&p.ty, false, ctx)?;
        sig.push(format!("{pname}: {ty_str}"));

        let ph = format!("${}", i + 1);
        if is_jsonb_param(&p.ty) {
            placeholders.push(ph);
            match driver {
                PgDriver::TokioPostgres | PgDriver::Postgres => {
                    let tmp = format!("__arg_{i}");
                    if p.ty.is_maybe() {
                        prep_lines.push(format!(
                            "let {tmp} = match &{pname} {{ Some(__v) => Some(serde_json::to_value(__v)?), None => None }};"
                        ));
                    } else {
                        prep_lines.push(format!("let {tmp} = serde_json::to_value(&{pname})?;"));
                    }
                    bind_exprs.push(format!("&{tmp} as &(dyn {krate}::types::ToSql + Sync)"));
                }
                PgDriver::Sqlx => {
                    if p.ty.is_maybe() {
                        bind_exprs.push(format!("{pname}.as_ref().map(sqlx::types::Json)"));
                    } else {
                        bind_exprs.push(format!("sqlx::types::Json(&{pname})"));
                    }
                }
            }
        } else {
            if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
                placeholders.push(format!("CAST(CAST({ph} AS {src_ty}) AS {pg_ty})"));
            } else {
                placeholders.push(ph);
            }
            match driver {
                PgDriver::TokioPostgres | PgDriver::Postgres => {
                    bind_exprs.push(format!("&{pname} as &(dyn {krate}::types::ToSql + Sync)"));
                }
                PgDriver::Sqlx => {
                    bind_exprs.push(format!("&{pname}"));
                }
            }
        }
    }
    Ok((sig, placeholders, prep_lines, bind_exprs))
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    driver: PgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    fields: &std::collections::BTreeMap<String, InterfaceType>,
    row_name: &str,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
) -> Result<(), String> {
    let async_kw = match driver {
        PgDriver::Postgres => "",
        PgDriver::TokioPostgres | PgDriver::Sqlx => "async ",
    };
    let (sig, placeholders, prep_lines, bind_exprs) = prepare_params(driver, params, ctx)?;
    let mut select_cols = Vec::with_capacity(fields.len());
    for (cname, cty) in fields {
        let qi = quote_pg_ident(cname);
        if string_cast_pg_type(cty, ctx).is_some() {
            select_cols.push(format!("CAST({qi} AS TEXT) AS {qi}"));
        } else {
            select_cols.push(qi);
        }
    }
    let select_list = if select_cols.is_empty() {
        "1 AS \"__empty\"".to_string()
    } else {
        select_cols.join(", ")
    };
    let sql = format!(
        "SELECT {select_list} FROM {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );

    let ret_ty = match cardinality {
        RowCardinality::Many => format!("Vec<{row_name}>"),
        RowCardinality::Optional => format!("Option<{row_name}>"),
        RowCardinality::One => row_name.to_string(),
    };
    let _ = writeln!(
        out,
        "    pub {async_kw}fn {}({}) -> Result<{ret_ty}, Error> {{",
        rust_ident(name),
        sig.join(", ")
    );
    for line in prep_lines {
        let _ = writeln!(out, "        {line}");
    }
    let _ = writeln!(out, "        const __SQL: &str = {sql:?};");

    match driver {
        PgDriver::TokioPostgres => {
            let _ = writeln!(
                out,
                "        let __rows = self.client.query(__SQL, &[{}]).await?;",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Postgres => {
            let _ = writeln!(
                out,
                "        let __rows = self.client.query(__SQL, &[{}])?;",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Sqlx => {
            out.push_str("        let __rows = sqlx::query(__SQL)\n");
            for b in &bind_exprs {
                let _ = writeln!(out, "            .bind({b})");
            }
            out.push_str("            .fetch_all(self.pool)\n            .await?;\n");
        }
    }

    let _ = writeln!(
        out,
        "        let mut __out = Vec::with_capacity(__rows.len());\n        \
for __row in __rows {{\n            \
__out.push({row_name} {{"
    );
    for (i, (cname, cty)) in fields.iter().enumerate() {
        let rust_ty = format_rust_type(cty, false, ctx)?;
        let getter = match driver {
            PgDriver::TokioPostgres | PgDriver::Postgres => {
                format!("__row.try_get::<usize, {rust_ty}>({i})?")
            }
            PgDriver::Sqlx => {
                format!("sqlx::Row::try_get::<{rust_ty}, usize>(&__row, {i})?")
            }
        };
        let _ = writeln!(out, "                {}: {getter},", rust_ident(cname));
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
{name:?},\n                \
__out.len()\n            \
)));\n        \
}}\n        \
Ok(__out.into_iter().next().unwrap())\n    \
}}\n"
            );
        }
    }
    Ok(())
}

fn emit_count_method(
    out: &mut String,
    driver: PgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
) -> Result<(), String> {
    let async_kw = match driver {
        PgDriver::Postgres => "",
        PgDriver::TokioPostgres | PgDriver::Sqlx => "async ",
    };
    let (sig, placeholders, prep_lines, bind_exprs) = prepare_params(driver, params, ctx)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );
    let _ = writeln!(
        out,
        "    pub {async_kw}fn {}({}) -> Result<i64, Error> {{",
        rust_ident(name),
        sig.join(", ")
    );
    for line in prep_lines {
        let _ = writeln!(out, "        {line}");
    }
    let _ = writeln!(out, "        const __SQL: &str = {sql:?};");
    match driver {
        PgDriver::TokioPostgres => {
            let _ = writeln!(
                out,
                "        let __row = self.client.query_one(__SQL, &[{}]).await?;\n        \
Ok(__row.try_get::<usize, i64>(0)?)\n    \
}}\n",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Postgres => {
            let _ = writeln!(
                out,
                "        let __row = self.client.query_one(__SQL, &[{}])?;\n        \
Ok(__row.try_get::<usize, i64>(0)?)\n    \
}}\n",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Sqlx => {
            out.push_str("        let __row = sqlx::query(__SQL)\n");
            for b in &bind_exprs {
                let _ = writeln!(out, "            .bind({b})");
            }
            out.push_str(
                "            .fetch_one(self.pool)\n            \
.await?;\n        \
Ok(sqlx::Row::try_get::<i64, usize>(&__row, 0)?)\n    \
}\n\n",
            );
        }
    }
    Ok(())
}

fn is_jsonb_param(ty: &InterfaceType) -> bool {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { .. } => false,
        InterfaceType::List { inner } => {
            !matches!(inner.unwrap_maybe(), InterfaceType::Scalar { .. })
        }
        _ => true,
    }
}

/// If a non-`text` PostgreSQL scalar (or list thereof) is mapped to Rust `String`, returns
/// `(text_param_type, target_pg_type)` so the extended query protocol sees `$k` as `TEXT`
/// (or `TEXT[]`) before casting to the target PostgreSQL type.
fn string_cast_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<(String, String)> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name != "text" => {
            let mapped = ctx.config.rust_pg_scalar(name);
            if mapped == "String" || mapped == "std::string::String" {
                Some(("TEXT".to_string(), pg_sql_type_name(name)))
            } else {
                None
            }
        }
        InterfaceType::List { inner } => {
            string_cast_pg_type(inner, ctx).map(|(src, base)| (format!("{src}[]"), format!("{base}[]")))
        }
        _ => None,
    }
}

fn pg_sql_type_name(scalar: &str) -> String {
    match scalar {
        "bool" => "BOOLEAN".to_string(),
        "int" => "BIGINT".to_string(),
        "float8" => "DOUBLE PRECISION".to_string(),
        "numeric" => "NUMERIC".to_string(),
        "text" => "TEXT".to_string(),
        "bytea" => "BYTEA".to_string(),
        "uuid" => "UUID".to_string(),
        "timestamp" => "TIMESTAMP".to_string(),
        "timestamptz" => "TIMESTAMPTZ".to_string(),
        "date" => "DATE".to_string(),
        "time" => "TIME".to_string(),
        "interval" => "INTERVAL".to_string(),
        "json" => "JSON".to_string(),
        "jsonb" => "JSONB".to_string(),
        "inet" => "INET".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    driver: PgDriver,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    bytea_active: Option<&HashSet<(Vec<String>, String)>>,
    ctx: &GenContext<'_>,
) -> Result<(), String> {
    let async_kw = match driver {
        PgDriver::Postgres => "",
        PgDriver::TokioPostgres | PgDriver::Sqlx => "async ",
    };
    let (sig, placeholders, prep_lines, bind_exprs) = prepare_params(driver, params, ctx)?;
    let ret_ty = format_rust_type(return_type, false, ctx)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({}) AS _val",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );
    let empty_tp = HashMap::new();
    let norm_call =
        bytea_active.and_then(|active| norm_expr(return_type, "&mut __val", &empty_tp, active));
    let mut_kw = if norm_call.is_some() { "mut " } else { "" };

    let _ = writeln!(
        out,
        "    pub {async_kw}fn {}({}) -> Result<{ret_ty}, Error> {{",
        rust_ident(name),
        sig.join(", ")
    );
    for line in prep_lines {
        let _ = writeln!(out, "        {line}");
    }
    let _ = writeln!(out, "        const __SQL: &str = {sql:?};");
    match driver {
        PgDriver::TokioPostgres => {
            let _ = writeln!(
                out,
                "        let __row = self.client.query_one(__SQL, &[{}]).await?;\n        \
let {mut_kw}__val = __row.try_get::<usize, Option<serde_json::Value>>(0)?.unwrap_or(serde_json::Value::Null);",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Postgres => {
            let _ = writeln!(
                out,
                "        let __row = self.client.query_one(__SQL, &[{}])?;\n        \
let {mut_kw}__val = __row.try_get::<usize, Option<serde_json::Value>>(0)?.unwrap_or(serde_json::Value::Null);",
                bind_exprs.join(", ")
            );
        }
        PgDriver::Sqlx => {
            out.push_str("        let __row = sqlx::query(__SQL)\n");
            for b in &bind_exprs {
                let _ = writeln!(out, "            .bind({b})");
            }
            let _ = writeln!(
                out,
                "            .fetch_one(self.pool)\n            \
.await?;\n        \
let {mut_kw}__val = sqlx::Row::try_get::<Option<serde_json::Value>, usize>(&__row, 0)?.unwrap_or(serde_json::Value::Null);"
            );
        }
    }
    if let Some(norm) = norm_call {
        let _ = writeln!(out, "        {norm}?;");
    }
    let _ = writeln!(
        out,
        "        Ok(serde_json::from_value::<{ret_ty}>(__val)?)\n    }}\n"
    );
    Ok(())
}

type TypeKey = (Vec<String>, String);

fn collect_bytea_active_types(ctx: &GenContext<'_>) -> HashSet<TypeKey> {
    let mut active = HashSet::new();
    loop {
        let mut changed = false;
        for s in &ctx.all_interface.structs {
            let key = (s.module.clone(), s.name.clone());
            if !active.contains(&key)
                && s.fields
                    .iter()
                    .any(|f| type_may_have_bytea(&f.ty, &active))
            {
                active.insert(key);
                changed = true;
            }
        }
        for e in &ctx.all_interface.enums {
            let key = (e.module.clone(), e.name.clone());
            if !active.contains(&key)
                && e.variants.iter().any(|v| match &v.kind {
                    InterfaceVariantKind::Unit => false,
                    InterfaceVariantKind::Tuple { fields } => {
                        fields.iter().any(|f| type_may_have_bytea(f, &active))
                    }
                    InterfaceVariantKind::Struct { fields } => {
                        fields.iter().any(|f| type_may_have_bytea(&f.ty, &active))
                    }
                })
            {
                active.insert(key);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    active
}

fn type_may_have_bytea(ty: &InterfaceType, active: &HashSet<TypeKey>) -> bool {
    match ty {
        InterfaceType::Scalar { name } => name == "bytea",
        InterfaceType::TypeParam { .. } => true,
        InterfaceType::Maybe { inner } | InterfaceType::List { inner } => {
            type_may_have_bytea(inner, active)
        }
        InterfaceType::Tuple { items } => items.iter().any(|it| type_may_have_bytea(it, active)),
        InterfaceType::Struct { module, name, args }
        | InterfaceType::Enum { module, name, args } => {
            active.contains(&(module.clone(), name.clone()))
                || args.iter().any(|a| type_may_have_bytea(a, active))
        }
        _ => false,
    }
}

fn norm_struct_fn_name(module: &[String], name: &str) -> String {
    if module.is_empty() {
        format!("__rpcql_norm_struct_{name}")
    } else {
        format!("__rpcql_norm_struct_{}__{name}", module.join("__"))
    }
}

fn norm_enum_fn_name(module: &[String], name: &str) -> String {
    if module.is_empty() {
        format!("__rpcql_norm_enum_{name}")
    } else {
        format!("__rpcql_norm_enum_{}__{name}", module.join("__"))
    }
}

fn norm_sig(type_params: &[String]) -> (HashMap<String, String>, String, Vec<String>) {
    let mut tp_map = HashMap::new();
    let mut gen_params = Vec::new();
    let mut args = vec!["__val: &mut serde_json::Value".to_string()];
    for (i, tp) in type_params.iter().enumerate() {
        let fn_t = format!("__F{i}");
        let fn_v = format!("__f{i}");
        gen_params.push(format!(
            "{fn_t}: Fn(&mut serde_json::Value) -> Result<(), Error>"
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

fn norm_expr(
    ty: &InterfaceType,
    val_expr: &str,
    tp_map: &HashMap<String, String>,
    active: &HashSet<TypeKey>,
) -> Option<String> {
    match ty {
        InterfaceType::Scalar { name } if name == "bytea" => {
            Some(format!("__rpcql_decode_pg_bytea({val_expr})"))
        }
        InterfaceType::TypeParam { name } => tp_map.get(name).map(|fv| format!("{fv}({val_expr})")),
        InterfaceType::Maybe { inner } => {
            let inner_code = norm_expr(inner, "__v", tp_map, active)?;
            Some(format!(
                "{{ let __v = {val_expr}; if !__v.is_null() {{ {inner_code}?; }} Ok::<(), Error>(()) }}"
            ))
        }
        InterfaceType::List { inner } => {
            let inner_code = norm_expr(inner, "__it", tp_map, active)?;
            Some(format!(
                "{{ if let Some(__arr) = ({val_expr}).as_array_mut() {{ for __it in __arr {{ {inner_code}?; }} }} Ok::<(), Error>(()) }}"
            ))
        }
        InterfaceType::Tuple { items } => {
            let mut stmts = Vec::new();
            for (i, it) in items.iter().enumerate() {
                if let Some(code) = norm_expr(it, "__it", tp_map, active) {
                    stmts.push(format!("if let Some(__it) = __arr.get_mut({i}) {{ {code}?; }}"));
                }
            }
            if stmts.is_empty() {
                None
            } else {
                Some(format!(
                    "{{ if let Some(__arr) = ({val_expr}).as_array_mut() {{ {} }} Ok::<(), Error>(()) }}",
                    stmts.join(" ")
                ))
            }
        }
        InterfaceType::Struct { module, name, args }
        | InterfaceType::Enum { module, name, args } => {
            if !active.contains(&(module.clone(), name.clone())) {
                return None;
            }
            let fn_name = match ty {
                InterfaceType::Struct { .. } => norm_struct_fn_name(module, name),
                _ => norm_enum_fn_name(module, name),
            };
            let mut call_args = vec![val_expr.to_string()];
            for a in args {
                if let InterfaceType::TypeParam { name: tp } = a
                    && let Some(fv) = tp_map.get(tp)
                {
                    call_args.push(fv.clone());
                    continue;
                }
                match norm_expr(a, "__a", tp_map, active) {
                    Some(body) => call_args.push(format!("&|__a| {body}")),
                    None => call_args.push("&|_| Ok(())".to_string()),
                }
            }
            Some(format!("{fn_name}({})", call_args.join(", ")))
        }
        _ => None,
    }
}

fn emit_bytea_normalizers(out: &mut String, ctx: &GenContext<'_>, active: &HashSet<TypeKey>) {
    out.push_str(
        "\n#[allow(dead_code, clippy::all)]\n\
fn __rpcql_decode_pg_bytea(__val: &mut serde_json::Value) -> Result<(), Error> {\n    \
if let Some(__raw) = __val.as_str() {\n        \
let __hex = __raw\n            \
.strip_prefix(\"\\\\x\")\n            \
.or_else(|| __raw.strip_prefix(\"\\\\X\"))\n            \
.ok_or_else(|| {\n                \
Error::Json(<serde_json::Error as serde::de::Error>::custom(format!(\n                    \
\"expected \\\\x hex bytea, got `{__raw}`\"\n                \
)))\n            \
})?;\n        \
if __hex.len() % 2 != 0 {\n            \
return Err(Error::Json(<serde_json::Error as serde::de::Error>::custom(\n                \
format!(\"invalid bytea hex length: `{__raw}`\"),\n            \
)));\n        \
}\n        \
let mut __bytes = Vec::with_capacity(__hex.len() / 2);\n        \
for __pair in __hex.as_bytes().chunks_exact(2) {\n            \
match ((__pair[0] as char).to_digit(16), (__pair[1] as char).to_digit(16)) {\n                \
(Some(__h), Some(__l)) => {\n                    \
__bytes.push(serde_json::Value::Number((((__h << 4) | __l) as u8).into()));\n                \
}\n                \
_ => {\n                    \
return Err(Error::Json(<serde_json::Error as serde::de::Error>::custom(\n                        \
format!(\"invalid bytea hex string: `{__raw}`\"),\n                    \
)));\n                \
}\n            \
}\n        \
}\n        \
*__val = serde_json::Value::Array(__bytes);\n    \
}\n    \
Ok(())\n\
}\n",
    );

    for s in &ctx.all_interface.structs {
        if !active.contains(&(s.module.clone(), s.name.clone())) {
            continue;
        }
        let (tp_map, generics, args) = norm_sig(&s.type_params);
        let _ = writeln!(
            out,
            "\n#[allow(dead_code, non_snake_case, unused_variables, clippy::all)]\n\
fn {}{generics}({}) -> Result<(), Error> {{\n    \
if let Some(__obj) = __val.as_object_mut() {{",
            norm_struct_fn_name(&s.module, &s.name),
            args.join(", ")
        );
        for f in &s.fields {
            if let Some(code) = norm_expr(&f.ty, "__fv", &tp_map, active) {
                let _ = writeln!(
                    out,
                    "        if let Some(__fv) = __obj.get_mut({:?}) {{\n            {code}?;\n        }}",
                    f.name
                );
            }
        }
        out.push_str("    }\n    Ok(())\n}\n");
    }

    for e in &ctx.all_interface.enums {
        if !active.contains(&(e.module.clone(), e.name.clone())) {
            continue;
        }
        let (tp_map, generics, args) = norm_sig(&e.type_params);
        let _ = writeln!(
            out,
            "\n#[allow(dead_code, non_snake_case, unused_variables, clippy::all)]\n\
fn {}{generics}({}) -> Result<(), Error> {{\n    \
if let Some(__obj) = __val.as_object_mut() {{\n        \
if __obj.len() == 1 {{\n            \
if let Some((__vname, __payload)) = __obj.iter_mut().next() {{\n                \
match __vname.as_str() {{",
            norm_enum_fn_name(&e.module, &e.name),
            args.join(", ")
        );
        for v in &e.variants {
            match &v.kind {
                InterfaceVariantKind::Unit => {}
                InterfaceVariantKind::Tuple { fields } if fields.len() == 1 => {
                    if let Some(code) = norm_expr(&fields[0], "__payload", &tp_map, active) {
                        let _ = writeln!(
                            out,
                            "                    {:?} => {{ {code}?; }}",
                            v.name
                        );
                    }
                }
                InterfaceVariantKind::Tuple { fields } => {
                    let mut stmts = Vec::new();
                    for (i, fty) in fields.iter().enumerate() {
                        if let Some(code) = norm_expr(fty, "__it", &tp_map, active) {
                            stmts.push(format!(
                                "if let Some(__it) = __arr.get_mut({i}) {{ {code}?; }}"
                            ));
                        }
                    }
                    if !stmts.is_empty() {
                        let _ = writeln!(
                            out,
                            "                    {:?} => {{\n                        \
if let Some(__arr) = __payload.as_array_mut() {{ {} }}\n                    \
}}",
                            v.name,
                            stmts.join(" ")
                        );
                    }
                }
                InterfaceVariantKind::Struct { fields } => {
                    let mut stmts = Vec::new();
                    for f in fields {
                        if let Some(code) = norm_expr(&f.ty, "__fv", &tp_map, active) {
                            stmts.push(format!(
                                "if let Some(__fv) = __fobj.get_mut({:?}) {{ {code}?; }}",
                                f.name
                            ));
                        }
                    }
                    if !stmts.is_empty() {
                        let _ = writeln!(
                            out,
                            "                    {:?} => {{\n                        \
if let Some(__fobj) = __payload.as_object_mut() {{ {} }}\n                    \
}}",
                            v.name,
                            stmts.join(" ")
                        );
                    }
                }
            }
        }
        out.push_str(
            "                    _ => {}\n                \
}\n            \
}\n        \
}\n    \
}\n    \
Ok(())\n\
}\n",
        );
    }
}

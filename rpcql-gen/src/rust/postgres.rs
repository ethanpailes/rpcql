use super::{emit_doc, format_rust_type, row_struct_name, rust_ident};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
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

    let _ = writeln!(
        out,
        "#[allow(dead_code, clippy::all)]\n\
#[derive(Debug)]\n\
pub enum Error {{\n    \
Db({krate}::Error),\n    \
Json(serde_json::Error),\n\
}}\n\n\
impl std::fmt::Display for Error {{\n    \
fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        \
match self {{\n            \
Self::Db(e) => write!(f, \"{{e}}\"),\n            \
Self::Json(e) => write!(f, \"rpcql json error: {{e}}\"),\n        \
}}\n    \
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

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "    ");
        let row_name = row_struct_name(&q.name);
        let pg_fn_name = q.pg_fn_name();
        emit_rows_method(
            out,
            driver,
            &schema_sql,
            &q.name,
            &pg_fn_name,
            &q.params,
            &q.returns.fields,
            &row_name,
            ctx,
        )?;
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "    ");
        let pg_fn_name = m.pg_fn_name();
        match &m.returns {
            InterfaceModReturn::Rows { fields } => {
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

    let _ = writeln!(
        out,
        "    pub {async_kw}fn {}({}) -> Result<Vec<{row_name}>, Error> {{",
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
}\n        \
Ok(__out)\n    \
}\n\n",
    );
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

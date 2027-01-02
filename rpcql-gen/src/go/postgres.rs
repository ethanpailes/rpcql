use super::{
    emit_decode_stmt, emit_doc, format_go_type, format_params_sig, row_struct_name, to_camel_case,
    to_pascal_case, DecodeHelpers,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GoPgDriver {
    Pgx,
    DatabaseSql,
}

impl GoPgDriver {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "pgx" => Ok(Self::Pgx),
            "database-sql" => Ok(Self::DatabaseSql),
            other => Err(format!(
                "unsupported Go PostgreSQL driver `{other}` (expected `pgx` or `database-sql`)"
            )),
        }
    }
}

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    helpers: &mut DecodeHelpers,
) -> Result<(), String> {
    let driver = GoPgDriver::parse(ctx.driver)?;
    imports.insert("context".to_string());
    match driver {
        GoPgDriver::Pgx => {
            imports.insert("github.com/jackc/pgx/v5".to_string());
            out.push_str(
                "// DBTX is satisfied by *pgx.Conn, *pgxpool.Pool, and pgx.Tx.\n\
type DBTX interface {\n\
\tQuery(ctx context.Context, sql string, args ...any) (pgx.Rows, error)\n\
\tQueryRow(ctx context.Context, sql string, args ...any) pgx.Row\n\
}\n\n",
            );
        }
        GoPgDriver::DatabaseSql => {
            imports.insert("database/sql".to_string());
            out.push_str(
                "// DBTX is satisfied by *sql.DB, *sql.Conn, and *sql.Tx.\n\
type DBTX interface {\n\
\tQueryContext(ctx context.Context, query string, args ...any) (*sql.Rows, error)\n\
\tQueryRowContext(ctx context.Context, query string, args ...any) *sql.Row\n\
}\n\n",
            );
        }
    }

    let _ = writeln!(
        out,
        "type {client_name} struct {{\n\tdb DBTX\n}}\n\n\
func New{client_name}(db DBTX) *{client_name} {{\n\treturn &{client_name}{{db: db}}\n}}\n"
    );

    let schema_sql = quote_pg_ident(ctx.pg_schema);
    let mut need_array_helper = false;

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "");
        let pg_fn_name = q.pg_fn_name();
        if let Some(rt) = &q.return_type {
            emit_value_method(
                out,
                driver,
                client_name,
                &schema_sql,
                &q.name,
                &pg_fn_name,
                &q.params,
                rt,
                ctx,
                imports,
                helpers,
                &mut need_array_helper,
            )?;
            continue;
        }
        let row_name = row_struct_name(&q.name);
        emit_rows_method(
            out,
            driver,
            client_name,
            &schema_sql,
            &q.name,
            &pg_fn_name,
            &q.params,
            &q.returns.fields,
            &row_name,
            RowCardinality::Many,
            ctx,
            imports,
            &mut need_array_helper,
        )?;
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "");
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
                    client_name,
                    &schema_sql,
                    &m.name,
                    &pg_fn_name,
                    &m.params,
                    fields,
                    &row_name,
                    *cardinality,
                    ctx,
                    imports,
                    &mut need_array_helper,
                )?;
            }
            InterfaceModReturn::Count => {
                emit_count_method(
                    out,
                    driver,
                    client_name,
                    &schema_sql,
                    &m.name,
                    &pg_fn_name,
                    &m.params,
                    ctx,
                    imports,
                    &mut need_array_helper,
                )?;
            }
        }
    }

    if need_array_helper {
        imports.insert("fmt".to_string());
        imports.insert("reflect".to_string());
        imports.insert("strings".to_string());
        out.push_str(
            "func formatPgArray(slice any) string {\n\
\tv := reflect.ValueOf(slice)\n\
\tif !v.IsValid() || v.IsNil() || v.Len() == 0 {\n\
\t\treturn \"{}\"\n\
\t}\n\
\tvar b strings.Builder\n\
\tb.WriteByte('{')\n\
\tfor i := 0; i < v.Len(); i++ {\n\
\t\tif i > 0 {\n\
\t\t\tb.WriteByte(',')\n\
\t\t}\n\
\t\telem := v.Index(i)\n\
\t\tif elem.Kind() == reflect.Pointer {\n\
\t\t\tif elem.IsNil() {\n\
\t\t\t\tb.WriteString(\"NULL\")\n\
\t\t\t\tcontinue\n\
\t\t\t}\n\
\t\t\telem = elem.Elem()\n\
\t\t}\n\
\t\ts := fmt.Sprint(elem.Interface())\n\
\t\tb.WriteByte('\"')\n\
\t\ts = strings.ReplaceAll(s, \"\\\\\", \"\\\\\\\\\")\n\
\t\ts = strings.ReplaceAll(s, \"\\\"\", \"\\\\\\\"\")\n\
\t\tb.WriteString(s)\n\
\t\tb.WriteByte('\"')\n\
\t}\n\
\tb.WriteByte('}')\n\
\treturn b.String()\n\
}\n",
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_params(
    driver: GoPgDriver,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    need_array_helper: &mut bool,
) -> Result<(Vec<String>, Vec<String>, Vec<String>, Vec<String>), String> {
    let sig = format_params_sig(params, ctx, imports, true)?;
    let mut placeholders = Vec::with_capacity(params.len());
    let mut prep_lines = Vec::new();
    let mut bind_exprs = Vec::new();

    for (i, p) in params.iter().enumerate() {
        let pname = to_camel_case(&p.name);
        let ph = format!("${}", i + 1);
        if is_jsonb_param(&p.ty) {
            imports.insert("encoding/json".to_string());
            let tmp = format!("arg{i}");
            if p.ty.is_maybe() {
                prep_lines.push(format!("var {tmp} any"));
                prep_lines.push(format!("if {pname} != nil {{"));
                prep_lines.push(format!("\traw{i}, err := json.Marshal({pname})"));
                prep_lines.push("\tif err != nil {\n\t\treturn zero, err\n\t}".to_string());
                prep_lines.push(format!("\t{tmp} = raw{i}"));
                prep_lines.push("}".to_string());
            } else {
                prep_lines.push(format!("{tmp}, err := json.Marshal({pname})"));
                prep_lines.push("if err != nil {\n\treturn zero, err\n}".to_string());
            }
            if driver == GoPgDriver::DatabaseSql {
                placeholders.push(format!("CAST({ph} AS JSONB)"));
            } else {
                placeholders.push(ph);
            }
            bind_exprs.push(tmp);
        } else if let InterfaceType::List { inner } = p.ty.unwrap_maybe() {
            match driver {
                GoPgDriver::DatabaseSql => {
                    *need_array_helper = true;
                    let elem_pg = match inner.unwrap_maybe() {
                        InterfaceType::Scalar { name } => pg_sql_type_name(name),
                        _ => "TEXT".to_string(),
                    };
                    placeholders.push(format!("CAST(CAST({ph} AS TEXT) AS {elem_pg}[])"));
                    bind_exprs.push(format!("formatPgArray({pname})"));
                }
                GoPgDriver::Pgx => {
                    let ty_str = format_go_type(&p.ty, false, ctx, imports)?;
                    if !p.ty.is_maybe() {
                        prep_lines.push(format!("if {pname} == nil {{\n\t{pname} = {ty_str}{{}}\n}}"));
                    }
                    if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
                        placeholders.push(format!("CAST(CAST({ph} AS {src_ty}) AS {pg_ty})"));
                    } else {
                        placeholders.push(ph);
                    }
                    bind_exprs.push(pname);
                }
            }
        } else {
            if let Some((src_ty, pg_ty)) = string_cast_pg_type(&p.ty, ctx) {
                placeholders.push(format!("CAST(CAST({ph} AS {src_ty}) AS {pg_ty})"));
            } else {
                placeholders.push(ph);
            }
            bind_exprs.push(pname);
        }
    }
    Ok((sig, placeholders, prep_lines, bind_exprs))
}

#[allow(clippy::too_many_arguments)]
fn emit_value_method(
    out: &mut String,
    driver: GoPgDriver,
    client_name: &str,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    return_type: &InterfaceType,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    helpers: &mut DecodeHelpers,
    need_array_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, prep_lines, bind_exprs) =
        prepare_params(driver, params, ctx, imports, need_array_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );
    let method = to_pascal_case(name);
    let is_unit = matches!(return_type, InterfaceType::Unit);
    if is_unit {
        let _ = writeln!(
            out,
            "func (c *{client_name}) {method}({}) error {{",
            sig.join(", ")
        );
    } else {
        let ret_ty = format_go_type(return_type, false, ctx, imports)?;
        let _ = writeln!(
            out,
            "func (c *{client_name}) {method}({}) (zero {ret_ty}, err error) {{",
            sig.join(", ")
        );
    }
    for line in prep_lines {
        let adjusted = if is_unit {
            line.replace("return zero, err", "return err")
        } else {
            line
        };
        for sub in adjusted.lines() {
            let _ = writeln!(out, "\t{sub}");
        }
    }
    let query_row_fn = match driver {
        GoPgDriver::Pgx => "QueryRow",
        GoPgDriver::DatabaseSql => "QueryRowContext",
    };
    let args_part = if bind_exprs.is_empty() {
        String::new()
    } else {
        format!(", {}", bind_exprs.join(", "))
    };
    let _ = writeln!(out, "\tconst querySQL = {sql:?}");
    out.push_str("\tvar raw []byte\n");
    if is_unit {
        let _ = writeln!(
            out,
            "\tif err := c.db.{query_row_fn}(ctx, querySQL{args_part}).Scan(&raw); err != nil {{\n\t\treturn err\n\t}}\n\treturn nil\n}}\n"
        );
    } else {
        let _ = writeln!(
            out,
            "\tif err := c.db.{query_row_fn}(ctx, querySQL{args_part}).Scan(&raw); err != nil {{\n\t\treturn zero, err\n\t}}"
        );
        let mut counter = 0usize;
        emit_decode_stmt(
            out,
            "\t",
            "raw",
            "out",
            return_type,
            "zero",
            ctx,
            imports,
            helpers,
            &mut counter,
        )?;
        out.push_str("\treturn out, nil\n}\n\n");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    driver: GoPgDriver,
    client_name: &str,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    row_name: &str,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    need_array_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, prep_lines, bind_exprs) =
        prepare_params(driver, params, ctx, imports, need_array_helper)?;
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

    let method = to_pascal_case(name);
    let (ret_ty, err_ret) = match cardinality {
        RowCardinality::Many => (format!("[]{row_name}"), "nil"),
        RowCardinality::Optional => (format!("*{row_name}"), "nil"),
        RowCardinality::One => {
            imports.insert("fmt".to_string());
            (row_name.to_string(), "zero")
        }
    };
    let _ = writeln!(
        out,
        "func (c *{client_name}) {method}({}) (zero {ret_ty}, err error) {{",
        sig.join(", ")
    );
    for line in prep_lines {
        for sub in line.lines() {
            let _ = writeln!(out, "\t{sub}");
        }
    }
    let query_fn = match driver {
        GoPgDriver::Pgx => "Query",
        GoPgDriver::DatabaseSql => "QueryContext",
    };
    let args_part = if bind_exprs.is_empty() {
        String::new()
    } else {
        format!(", {}", bind_exprs.join(", "))
    };
    let _ = writeln!(out, "\tconst querySQL = {sql:?}");
    let _ = writeln!(out, "\trows, err := c.db.{query_fn}(ctx, querySQL{args_part})");
    let _ = writeln!(
        out,
        "\tif err != nil {{\n\t\treturn {err_ret}, err\n\t}}\n\tdefer rows.Close()\n"
    );
    let _ = writeln!(out, "\tout := []{row_name}{{}}");
    out.push_str("\tfor rows.Next() {\n");
    let _ = writeln!(out, "\t\tvar row {row_name}");
    if fields.is_empty() {
        let _ = writeln!(
            out,
            "\t\tvar dummy int64\n\t\tif err := rows.Scan(&dummy); err != nil {{\n\t\t\treturn {err_ret}, err\n\t\t}}"
        );
    } else {
        let scans: Vec<String> = fields
            .keys()
            .map(|cname| format!("&row.{}", to_pascal_case(cname)))
            .collect();
        let _ = writeln!(
            out,
            "\t\tif err := rows.Scan({}); err != nil {{\n\t\t\treturn {err_ret}, err\n\t\t}}",
            scans.join(", ")
        );
    }
    out.push_str("\t\tout = append(out, row)\n\t}\n");
    let _ = writeln!(
        out,
        "\tif err := rows.Err(); err != nil {{\n\t\treturn {err_ret}, err\n\t}}"
    );
    match cardinality {
        RowCardinality::Many => {
            out.push_str("\treturn out, nil\n}\n\n");
        }
        RowCardinality::Optional => {
            out.push_str("\tif len(out) == 0 {\n\t\treturn nil, nil\n\t}\n\treturn &out[0], nil\n}\n\n");
        }
        RowCardinality::One => {
            let name_lit = serde_json::to_string(name).expect("string serialization is infallible");
            let _ = writeln!(
                out,
                "\tif len(out) != 1 {{\n\t\treturn zero, fmt.Errorf(\"rpcql modify %q: `one()` expected exactly 1 row, got %d\", {name_lit}, len(out))\n\t}}\n\treturn out[0], nil\n}}\n"
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_count_method(
    out: &mut String,
    driver: GoPgDriver,
    client_name: &str,
    schema_sql: &str,
    name: &str,
    pg_fn_name: &str,
    params: &[InterfaceField],
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    need_array_helper: &mut bool,
) -> Result<(), String> {
    let (sig, placeholders, prep_lines, bind_exprs) =
        prepare_params(driver, params, ctx, imports, need_array_helper)?;
    let sql = format!(
        "SELECT {schema_sql}.{}({})",
        quote_pg_ident(pg_fn_name),
        placeholders.join(", ")
    );
    let method = to_pascal_case(name);
    let _ = writeln!(
        out,
        "func (c *{client_name}) {method}({}) (zero int64, err error) {{",
        sig.join(", ")
    );
    for line in prep_lines {
        for sub in line.lines() {
            let _ = writeln!(out, "\t{sub}");
        }
    }
    let query_row_fn = match driver {
        GoPgDriver::Pgx => "QueryRow",
        GoPgDriver::DatabaseSql => "QueryRowContext",
    };
    let args_part = if bind_exprs.is_empty() {
        String::new()
    } else {
        format!(", {}", bind_exprs.join(", "))
    };
    let _ = writeln!(out, "\tconst querySQL = {sql:?}");
    let _ = writeln!(out, "\tvar count int64");
    let _ = writeln!(
        out,
        "\tif err := c.db.{query_row_fn}(ctx, querySQL{args_part}).Scan(&count); err != nil {{\n\t\treturn 0, err\n\t}}\n\treturn count, nil\n}}\n"
    );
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

fn string_cast_pg_type(ty: &InterfaceType, ctx: &GenContext<'_>) -> Option<(String, String)> {
    match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name != "text" => {
            let mapped = ctx.config.go_pg_scalar(name);
            if mapped == "string" {
                Some(("TEXT".to_string(), pg_sql_type_name(name)))
            } else {
                None
            }
        }
        InterfaceType::List { inner } => string_cast_pg_type(inner, ctx)
            .map(|(src, base)| (format!("{src}[]"), format!("{base}[]"))),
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

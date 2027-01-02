use postgres::types::{Format, IsNull, ToSql, Type as PgType};
use rpcql_core::{
    CompiledModule, CompiledTestPlan, Dialect, ParamBinding, ParamShape, ParamValue,
    RowCardinality, SqlQuery, Type,
};
use rpcql_interp::{
    EnumPayload, EnumTemplatePayload, Interpreter, ResultTemplate, TestDbHost, Value,
};
use rpcql_pg::{PgDialect, PgRuntime, PgScalar, pg_sql_type};
use rpcql_sqlite::{TestCaseOutcome, TestSummary};
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};

static SCHEMA_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct PgAnyNull;

impl std::fmt::Debug for PgAnyNull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NULL")
    }
}

impl ToSql for PgAnyNull {
    fn to_sql(
        &self,
        _ty: &PgType,
        _out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        Ok(IsNull::Yes)
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }

    postgres::types::to_sql_checked!();
}

/// Sends a string value using PostgreSQL's text wire format so Postgres parses `uuid`, `numeric`,
/// `jsonb`, `timestamptz`, `date`, `time`, `interval`, `inet`, and user `ENUM` types natively.
#[derive(Debug)]
pub(crate) struct PgTextParam(String);

impl ToSql for PgTextParam {
    fn to_sql(
        &self,
        _ty: &PgType,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }

    fn encode_format(&self, _ty: &PgType) -> Format {
        Format::Text
    }

    postgres::types::to_sql_checked!();
}

#[derive(Debug)]
pub(crate) enum PgParam {
    Null(PgAnyNull),
    Bool(bool),
    Int(i64),
    Float8(f64),
    Bytea(Vec<u8>),
    Text(PgTextParam),
}

impl PgParam {
    fn from_scalar(s: &PgScalar) -> Self {
        match s {
            PgScalar::Bool(b) => Self::Bool(*b),
            PgScalar::Int(i) => Self::Int(*i),
            PgScalar::Float8(f) => Self::Float8(*f),
            PgScalar::Bytea(b) => Self::Bytea(b.clone()),
            PgScalar::Numeric(t)
            | PgScalar::Text(t)
            | PgScalar::Uuid(t)
            | PgScalar::Timestamp(t)
            | PgScalar::Timestamptz(t)
            | PgScalar::Date(t)
            | PgScalar::Time(t)
            | PgScalar::Interval(t)
            | PgScalar::Json(t)
            | PgScalar::Jsonb(t)
            | PgScalar::Inet(t)
            | PgScalar::Opaque { value: t, .. } => Self::Text(PgTextParam(t.clone())),
        }
    }

    pub(crate) fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Null(n) => n,
            Self::Bool(b) => b,
            Self::Int(i) => i,
            Self::Float8(f) => f,
            Self::Bytea(b) => b,
            Self::Text(t) => t,
        }
    }
}

pub(crate) fn bind_pg_params(
    eval_params: &[ParamValue<PgScalar>],
    bindings: &[ParamBinding],
) -> Result<Vec<PgParam>, String> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        match binding {
            ParamBinding::Whole(idx) => match &eval_params[*idx] {
                ParamValue::Scalar(s) => out.push(PgParam::from_scalar(s)),
                ParamValue::Unknown => out.push(PgParam::Null(PgAnyNull)),
                ParamValue::List(items) => {
                    out.push(PgParam::Text(PgTextParam(format_pg_array(items))));
                }
            },
            ParamBinding::ListElem { param, index } => match &eval_params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => out.push(PgParam::from_scalar(s)),
                    None => out.push(PgParam::Null(PgAnyNull)),
                },
                _ => return Err("expected list param for ListElem binding".to_string()),
            },
        }
    }
    Ok(out)
}

fn format_pg_array(items: &[Option<PgScalar>]) -> String {
    let mut out = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            None => out.push_str("NULL"),
            Some(PgScalar::Bool(b)) => out.push_str(if *b { "true" } else { "false" }),
            Some(PgScalar::Int(n)) => out.push_str(&n.to_string()),
            Some(PgScalar::Float8(f)) => out.push_str(&f.to_string()),
            Some(PgScalar::Bytea(bytes)) => {
                out.push_str("\"\\\\x");
                for byte in bytes {
                    use std::fmt::Write;
                    let _ = write!(out, "{byte:02x}");
                }
                out.push('"');
            }
            Some(
                PgScalar::Numeric(t)
                | PgScalar::Text(t)
                | PgScalar::Uuid(t)
                | PgScalar::Timestamp(t)
                | PgScalar::Timestamptz(t)
                | PgScalar::Date(t)
                | PgScalar::Time(t)
                | PgScalar::Interval(t)
                | PgScalar::Json(t)
                | PgScalar::Jsonb(t)
                | PgScalar::Inet(t)
                | PgScalar::Opaque { value: t, .. },
            ) => {
                out.push('"');
                for ch in t.chars() {
                    if ch == '\\' || ch == '"' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_pg_bytea(ty: &Type) -> bool {
    let inner = match ty {
        Type::Maybe(i) => i.as_ref(),
        other => other,
    };
    matches!(inner, Type::Scalar(sc) if sc.as_str() == "bytea")
}

fn pg_select_list(alias: &str, row_fields: &BTreeMap<String, Type>) -> String {
    if row_fields.is_empty() {
        return "1".to_string();
    }
    row_fields
        .iter()
        .map(|(col, ty)| {
            let q = format!("{alias}.{}", quote_pg_ident(col));
            if is_pg_bytea(ty) {
                q
            } else {
                format!("{q}::text")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn decode_pg_row(
    row: &postgres::Row,
    row_fields: &BTreeMap<String, Type>,
) -> Result<Value<PgScalar>, String> {
    let mut map = BTreeMap::new();
    for (idx, (col, ty)) in row_fields.iter().enumerate() {
        let (nullable, inner) = match ty {
            Type::Maybe(i) => (true, i.as_ref()),
            other => (false, other),
        };
        let Type::Scalar(sc) = inner else {
            return Err(format!(
                "unexpected non-scalar column type `{inner}` for column `{col}` in PostgreSQL row"
            ));
        };
        let val = if sc.as_str() == "bytea" {
            let raw: Option<Vec<u8>> = row
                .try_get(idx)
                .map_err(|e| format!("failed to read bytea column `{col}`: {e}"))?;
            match raw {
                None if nullable => Value::Unknown,
                None => {
                    return Err(format!(
                        "unexpected SQL NULL for non-nullable column `{col}` of type `{ty}`"
                    ));
                }
                Some(b) => Value::Scalar(PgScalar::Bytea(b)),
            }
        } else {
            let raw: Option<String> = row
                .try_get(idx)
                .map_err(|e| format!("failed to read column `{col}`: {e}"))?;
            match raw {
                None if nullable => Value::Unknown,
                None => {
                    return Err(format!(
                        "unexpected SQL NULL for non-nullable column `{col}` of type `{ty}`"
                    ));
                }
                Some(s) => {
                    let scalar = match sc.as_str() {
                        "bool" => match s.as_str() {
                            "t" | "true" => PgScalar::Bool(true),
                            "f" | "false" => PgScalar::Bool(false),
                            _ => {
                                return Err(format!(
                                    "expected bool for column `{col}`, got `{s}`"
                                ));
                            }
                        },
                        "int" => PgScalar::Int(s.parse::<i64>().map_err(|e| {
                            format!("expected int for column `{col}`, got `{s}`: {e}")
                        })?),
                        "float8" => {
                            let f = match s.as_str() {
                                "NaN" | "nan" => f64::NAN,
                                "Infinity" | "infinity" => f64::INFINITY,
                                "-Infinity" | "-infinity" => f64::NEG_INFINITY,
                                _ => s.parse::<f64>().map_err(|e| {
                                    format!("expected float8 for column `{col}`, got `{s}`: {e}")
                                })?,
                            };
                            PgScalar::Float8(f)
                        }
                        "numeric" => PgScalar::Numeric(s),
                        "text" => PgScalar::Text(s),
                        "uuid" => PgScalar::Uuid(s),
                        "timestamp" => PgScalar::Timestamp(s),
                        "timestamptz" => PgScalar::Timestamptz(s),
                        "date" => PgScalar::Date(s),
                        "time" => PgScalar::Time(s),
                        "interval" => PgScalar::Interval(s),
                        "json" => PgScalar::Json(s),
                        "jsonb" => PgScalar::Jsonb(s),
                        "inet" => PgScalar::Inet(s),
                        other => PgScalar::Opaque {
                            ty: other.to_string(),
                            value: s,
                        },
                    };
                    Value::Scalar(scalar)
                }
            }
        };
        map.insert(col.clone(), val);
    }
    Ok(Value::Record(map))
}

fn render_pg_value_template(
    tpl: &ResultTemplate<PgScalar>,
    slots: &[Value<PgScalar>],
) -> Result<Value<PgScalar>, String> {
    match tpl {
        ResultTemplate::Scalar(s) => Ok(Value::Scalar(s.clone())),
        ResultTemplate::Unknown => Ok(Value::Unknown),
        ResultTemplate::Unit => Ok(Value::Unit),
        ResultTemplate::Tuple(items) => items
            .iter()
            .map(|it| render_pg_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Tuple),
        ResultTemplate::List(items) => items
            .iter()
            .map(|it| render_pg_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::List),
        ResultTemplate::Struct { struct_id, fields } => {
            let mut map = BTreeMap::new();
            for (k, v) in fields {
                map.insert(k.clone(), render_pg_value_template(v, slots)?);
            }
            Ok(Value::Struct {
                struct_id: *struct_id,
                fields: map,
            })
        }
        ResultTemplate::Enum {
            enum_id,
            variant,
            payload,
        } => {
            let p = match payload {
                EnumTemplatePayload::Unit => EnumPayload::Unit,
                EnumTemplatePayload::Tuple(items) => EnumPayload::Tuple(
                    items
                        .iter()
                        .map(|it| render_pg_value_template(it, slots))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                EnumTemplatePayload::Struct(fields) => {
                    let mut map = BTreeMap::new();
                    for (k, v) in fields {
                        map.insert(k.clone(), render_pg_value_template(v, slots)?);
                    }
                    EnumPayload::Struct(map)
                }
            };
            Ok(Value::Enum {
                enum_id: *enum_id,
                variant: variant.clone(),
                payload: p,
            })
        }
        ResultTemplate::Query(idx) => slots
            .get(*idx)
            .cloned()
            .ok_or_else(|| format!("missing materialized result for query slot {idx}")),
    }
}

fn seed_pg_rows(
    client: &mut postgres::Client,
    module: &CompiledModule,
    table: &str,
    rows: &[Vec<(String, Value<PgScalar>)>],
) -> Result<(), String> {
    let ts = module
        .schema
        .get(table)
        .ok_or_else(|| format!("unknown table `{table}` in schema"))?;
    let tbl_sql = quote_pg_ident(table);
    for row in rows {
        if row.is_empty() {
            client
                .execute(&format!("INSERT INTO {tbl_sql} DEFAULT VALUES"), &[])
                .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
            continue;
        }
        let mut cols = Vec::with_capacity(row.len());
        let mut placeholders = Vec::with_capacity(row.len());
        let mut params = Vec::with_capacity(row.len());
        for (i, (col, val)) in row.iter().enumerate() {
            cols.push(quote_pg_ident(col));
            let col_ty = ts
                .columns
                .get(col)
                .ok_or_else(|| format!("unknown column `{col}` on table `{table}`"))?;
            let sql_ty = ts
                .custom_types
                .get(col)
                .map(|ct| quote_pg_ident(ct))
                .unwrap_or_else(|| pg_sql_type(col_ty));
            placeholders.push(format!("${}::{sql_ty}", i + 1));
            let p = match val {
                Value::Scalar(s) => PgParam::from_scalar(s),
                Value::Unknown | Value::Unit => PgParam::Null(PgAnyNull),
                other => {
                    return Err(format!(
                        "cannot bind non-scalar value `{}` in seed row",
                        rpcql_interp::format_value(other)
                    ));
                }
            };
            params.push(p);
        }
        let sql = format!(
            "INSERT INTO {tbl_sql} ({}) VALUES ({})",
            cols.join(", "),
            placeholders.join(", ")
        );
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(PgParam::as_to_sql).collect();
        client
            .execute(&sql, &refs)
            .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
    }
    Ok(())
}

struct PgTestHost<'a> {
    client: &'a mut postgres::Client,
    schema_module: &'a CompiledModule,
}

fn with_stmt_savepoint<T>(
    client: &mut postgres::Client,
    f: impl FnOnce(&mut postgres::Client) -> Result<T, String>,
) -> Result<T, String> {
    client
        .batch_execute("SAVEPOINT rpcql_stmt;")
        .map_err(|e| format!("PostgreSQL savepoint error: {e}"))?;
    match f(client) {
        Ok(val) => {
            client
                .batch_execute("RELEASE SAVEPOINT rpcql_stmt;")
                .map_err(|e| format!("PostgreSQL release savepoint error: {e}"))?;
            Ok(val)
        }
        Err(err) => {
            let _ = client.batch_execute(
                "ROLLBACK TO SAVEPOINT rpcql_stmt; RELEASE SAVEPOINT rpcql_stmt;",
            );
            Err(err)
        }
    }
}

impl TestDbHost<PgScalar> for PgTestHost<'_> {
    fn exec_query(
        &mut self,
        module: &CompiledModule,
        query_name: &str,
        args: Vec<Value<PgScalar>>,
    ) -> Result<Value<PgScalar>, String> {
        let interp = Interpreter::new(module, &PgRuntime);
        let eval_out = interp
            .eval_query_value(query_name, args)
            .map_err(|e| e.to_string())?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();

        let mut slot_results = Vec::with_capacity(eval_out.queries.len());
        for slot in &eval_out.queries {
            let SqlQuery {
                sql,
                param_bindings,
            } = PgDialect
                .lower_to_sql(&slot.graph, &shapes)
                .map_err(|e| e.to_string())?;
            let params = bind_pg_params(&eval_out.params, &param_bindings)?;
            let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(PgParam::as_to_sql).collect();
            let select = pg_select_list("_q", &slot.row_type.fields);
            let wrapped = format!("SELECT {select} FROM ({sql}) AS _q");
            let pg_rows = with_stmt_savepoint(self.client, |c| {
                c.query(&wrapped, &refs)
                    .map_err(|e| format!("PostgreSQL error in query `{query_name}`: {e}"))
            })?;
            let mut decoded_rows = Vec::with_capacity(pg_rows.len());
            for row in &pg_rows {
                decoded_rows.push(decode_pg_row(row, &slot.row_type.fields)?);
            }
            let mat = match slot.cardinality {
                RowCardinality::Many => Value::List(decoded_rows),
                RowCardinality::Optional => decoded_rows.into_iter().next().unwrap_or(Value::Unknown),
                RowCardinality::One => match decoded_rows.len() {
                    0 => {
                        return Err(format!(
                            "query `{query_name}`: `one()` expected exactly 1 row, got 0"
                        ));
                    }
                    1 => decoded_rows.into_iter().next().unwrap(),
                    _ => {
                        return Err(format!(
                            "query `{query_name}`: `one()` expected exactly 1 row, got more than 1"
                        ));
                    }
                },
            };
            slot_results.push(mat);
        }
        render_pg_value_template(&eval_out.template, &slot_results)
    }

    fn exec_modify(
        &mut self,
        module: &CompiledModule,
        mod_name: &str,
        args: Vec<Value<PgScalar>>,
    ) -> Result<Value<PgScalar>, String> {
        let interp = Interpreter::new(module, &PgRuntime);
        let eval_out = interp
            .eval_modify(mod_name, args)
            .map_err(|e| e.to_string())?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let lowered = rpcql_pg::sql::lower_mod_with_catalog(
            &eval_out.plan,
            &shapes,
            Some(&module.schema),
        )
        .map_err(|e| e.to_string())?;
        let row_info: Option<(RowCardinality, &BTreeMap<String, Type>)> = eval_out
            .return_type
            .mod_return_row()
            .and_then(|(cardinality, ty)| match ty {
                Type::Record(rec) => Some((cardinality, &rec.fields)),
                _ => None,
            });
        let Some(SqlQuery {
            sql,
            param_bindings,
        }) = lowered
        else {
            return match row_info {
                Some((RowCardinality::One, _)) => {
                    Err(format!("modify `{mod_name}` expected exactly 1 row, got 0"))
                }
                Some((RowCardinality::Optional, _)) => Ok(Value::Unknown),
                Some((RowCardinality::Many, _)) => Ok(Value::List(Vec::new())),
                None => Ok(Value::Scalar(PgScalar::Int(0))),
            };
        };
        let params = bind_pg_params(&eval_out.params, &param_bindings)?;
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(PgParam::as_to_sql).collect();
        if let Some((cardinality, fields)) = row_info {
            let select = pg_select_list("_m", fields);
            let wrapped = format!("WITH _m AS ({sql}) SELECT {select} FROM _m");
            // Enforce `one()` inside the savepoint so 0 or >1 returned rows roll back the DML.
            let pg_rows = with_stmt_savepoint(self.client, |c| {
                let rows = c
                    .query(&wrapped, &refs)
                    .map_err(|e| format!("PostgreSQL error in modify `{mod_name}`: {e}"))?;
                if cardinality == RowCardinality::One && rows.len() != 1 {
                    return Err(format!(
                        "modify `{mod_name}` expected exactly 1 row, got {}",
                        rows.len()
                    ));
                }
                Ok(rows)
            })?;
            match cardinality {
                RowCardinality::Many => {
                    let mut out = Vec::with_capacity(pg_rows.len());
                    for row in &pg_rows {
                        out.push(decode_pg_row(row, fields)?);
                    }
                    Ok(Value::List(out))
                }
                RowCardinality::Optional => match pg_rows.first() {
                    Some(row) => decode_pg_row(row, fields),
                    None => Ok(Value::Unknown),
                },
                RowCardinality::One => decode_pg_row(&pg_rows[0], fields),
            }
        } else {
            let affected = with_stmt_savepoint(self.client, |c| {
                c.execute(&sql, &refs)
                    .map_err(|e| format!("PostgreSQL error in modify `{mod_name}`: {e}"))
            })?;
            Ok(Value::Scalar(PgScalar::Int(affected as i64)))
        }
    }

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<PgScalar>)>>,
    ) -> Result<(), String> {
        let schema_module = self.schema_module;
        with_stmt_savepoint(self.client, |c| seed_pg_rows(c, schema_module, table, &rows))
    }
}

fn apply_pg_db_chain(
    client: &mut postgres::Client,
    plan: &CompiledTestPlan,
    db_id: usize,
    interp: &Interpreter<'_, PgRuntime>,
) -> Result<(), String> {
    let mut chain = Vec::new();
    let mut cur = Some(db_id);
    while let Some(id) = cur {
        chain.push(id);
        cur = plan.dbs[id].parent;
    }
    chain.reverse();
    for id in chain {
        for seed in &plan.dbs[id].seeds {
            let mut eval_rows = Vec::with_capacity(seed.rows.len());
            for row in &seed.rows {
                let mut cols = Vec::with_capacity(row.len());
                for (k, e) in row {
                    let v = interp.eval_expr_standalone(e).map_err(|err| {
                        format!(
                            "failed to evaluate seed expression in db `{}` table `{}`: {err}",
                            plan.dbs[id].name, seed.table
                        )
                    })?;
                    cols.push((k.clone(), v));
                }
                eval_rows.push(cols);
            }
            seed_pg_rows(client, &plan.module, &seed.table, &eval_rows)?;
        }
    }
    Ok(())
}

pub fn run_test_plan(
    plan: &CompiledTestPlan,
    ddl_sql: &str,
    db_url: &str,
    filter: Option<&str>,
) -> Result<TestSummary, String> {
    let interp = Interpreter::new(&plan.module, &PgRuntime);
    let mut planned_cases = Vec::new();
    for suite in &plan.suites {
        let suite_prefix = if suite.module.is_empty() {
            suite.name.clone()
        } else {
            format!("{}::{}", suite.module.join("::"), suite.name)
        };
        for test in &suite.tests {
            if test.cases.is_empty() {
                let full_name = format!("{suite_prefix}::{}", test.name);
                if let Some(f) = filter
                    && !full_name.contains(f)
                {
                    continue;
                }
                planned_cases.push((planned_cases.len(), test.db, test, full_name, Vec::new()));
            } else {
                for c in &test.cases {
                    let full_name = format!("{suite_prefix}::{} [{}]", test.name, c.label);
                    if let Some(f) = filter
                        && !full_name.contains(f)
                    {
                        continue;
                    }
                    let mut vals = Vec::with_capacity(c.args.len());
                    for a in &c.args {
                        let v = interp.eval_expr_standalone(a).map_err(|e| {
                            format!(
                                "failed to evaluate param case `{}` of `{suite_prefix}::{}`: {e}",
                                c.label, test.name
                            )
                        })?;
                        vals.push(v);
                    }
                    planned_cases.push((planned_cases.len(), test.db, test, full_name, vals));
                }
            }
        }
    }

    if planned_cases.is_empty() {
        return Ok(TestSummary::default());
    }

    let mut client = postgres::Client::connect(db_url, postgres::NoTls)
        .map_err(|e| format!("failed to connect to PostgreSQL: {e}"))?;
    let seq = SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_schema = format!("rpcql_test_{}_{seq}", std::process::id());
    let temp_schema_sql = quote_pg_ident(&temp_schema);

    client
        .batch_execute(&format!(
            "BEGIN; CREATE SCHEMA {temp_schema_sql}; SET LOCAL search_path TO {temp_schema_sql}, public;"
        ))
        .map_err(|e| format!("failed to create temporary PostgreSQL schema: {e}"))?;

    let ddl_res = client
        .batch_execute(ddl_sql)
        .map_err(|e| format!("failed to apply schema DDL on PostgreSQL: {e}"));
    if let Err(err) = ddl_res {
        let _ = client.batch_execute("ROLLBACK;");
        return Err(err);
    }

    // Group cases by `db` fixture so each fixture is seeded once behind a SAVEPOINT.
    let mut by_db: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
    for (idx, db_id, _, _, _) in &planned_cases {
        by_db.entry(*db_id).or_default().push(*idx);
    }
    let mut outcomes_by_idx: HashMap<usize, TestCaseOutcome> = HashMap::new();
    let mut passed = 0usize;
    let mut failed = 0usize;

    for (db_id, indices) in by_db {
        if let Err(e) = client.batch_execute("SAVEPOINT rpcql_db;") {
            let _ = client.batch_execute("ROLLBACK;");
            return Err(format!("failed to start db savepoint: {e}"));
        }
        if let Some(id) = db_id
            && let Err(e) = apply_pg_db_chain(&mut client, plan, id, &interp)
        {
            let _ = client.batch_execute("ROLLBACK;");
            return Err(e);
        }
        for idx in indices {
            let (_, _, test, ref full_name, ref args) = planned_cases[idx];
            if let Err(e) = client.batch_execute("SAVEPOINT rpcql_case;") {
                let _ = client.batch_execute("ROLLBACK;");
                return Err(format!("failed to start case savepoint: {e}"));
            }
            let mut host = PgTestHost {
                client: &mut client,
                schema_module: &plan.module,
            };
            let res = interp.eval_test(test, args.clone(), &mut host);
            let _ = client.batch_execute("ROLLBACK TO SAVEPOINT rpcql_case; RELEASE SAVEPOINT rpcql_case;");
            match res {
                Ok(()) => {
                    passed += 1;
                    outcomes_by_idx.insert(
                        idx,
                        TestCaseOutcome {
                            full_name: full_name.clone(),
                            error: None,
                        },
                    );
                }
                Err(err) => {
                    failed += 1;
                    outcomes_by_idx.insert(
                        idx,
                        TestCaseOutcome {
                            full_name: full_name.clone(),
                            error: Some(err.to_string()),
                        },
                    );
                }
            }
        }
        let _ = client.batch_execute("ROLLBACK TO SAVEPOINT rpcql_db; RELEASE SAVEPOINT rpcql_db;");
    }

    let _ = client.batch_execute("ROLLBACK;");
    let mut outcomes = Vec::with_capacity(planned_cases.len());
    for i in 0..planned_cases.len() {
        if let Some(o) = outcomes_by_idx.remove(&i) {
            outcomes.push(o);
        }
    }
    Ok(TestSummary {
        passed,
        failed,
        outcomes,
    })
}

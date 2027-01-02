use mysql::prelude::*;
use rpcql_core::{
    CompiledModule, CompiledTestPlan, Dialect, ParamBinding, ParamShape, ParamValue,
    RowCardinality, SqlQuery, Type,
};
use rpcql_interp::{
    EnumPayload, EnumTemplatePayload, Interpreter, ResultTemplate, TestDbHost, Value,
};
use rpcql_mysql::{MariadbDialect, MysqlDialect, MysqlRuntime, MysqlScalar};
use rpcql_sqlite::{TestCaseOutcome, TestSummary};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};

static DB_SEQ: AtomicU64 = AtomicU64::new(0);

fn quote_mysql_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn scalar_to_mysql(s: &MysqlScalar) -> mysql::Value {
    match s {
        MysqlScalar::Bool(b) => mysql::Value::Int(if *b { 1 } else { 0 }),
        MysqlScalar::Int(i) => mysql::Value::Int(*i),
        MysqlScalar::Float8(f) => mysql::Value::Double(*f),
        MysqlScalar::Blob(b) => mysql::Value::Bytes(b.clone()),
        MysqlScalar::Numeric(t)
        | MysqlScalar::Text(t)
        | MysqlScalar::Datetime(t)
        | MysqlScalar::Timestamp(t)
        | MysqlScalar::Date(t)
        | MysqlScalar::Time(t)
        | MysqlScalar::Json(t) => mysql::Value::Bytes(t.as_bytes().to_vec()),
    }
}

pub(crate) fn bind_mysql_params(
    eval_params: &[ParamValue<MysqlScalar>],
    bindings: &[ParamBinding],
) -> Result<Vec<mysql::Value>, String> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        match binding {
            ParamBinding::Whole(idx) => match &eval_params[*idx] {
                ParamValue::Scalar(s) => out.push(scalar_to_mysql(s)),
                ParamValue::Unknown => out.push(mysql::Value::NULL),
                ParamValue::List(_) => {
                    return Err("unexpected whole list param in MySQL test runner".to_string());
                }
            },
            ParamBinding::ListElem { param, index } => match &eval_params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => out.push(scalar_to_mysql(s)),
                    None => out.push(mysql::Value::NULL),
                },
                _ => return Err("expected list param for ListElem binding".to_string()),
            },
        }
    }
    Ok(out)
}

fn decode_mysql_cell(val: &mysql::Value, ty: &Type) -> Result<Value<MysqlScalar>, String> {
    if matches!(val, mysql::Value::NULL) {
        return if matches!(ty, Type::Maybe(_)) {
            Ok(Value::Unknown)
        } else {
            Err(format!(
                "unexpected SQL NULL for non-nullable column type `{ty}`"
            ))
        };
    }
    let inner = match ty {
        Type::Maybe(i) => i.as_ref(),
        other => other,
    };
    let Type::Scalar(sc) = inner else {
        return Err(format!("unexpected non-scalar column type `{inner}` in MySQL row"));
    };
    let as_string = || -> Result<String, String> {
        match val {
            mysql::Value::Bytes(b) => {
                String::from_utf8(b.clone()).map_err(|e| format!("invalid UTF-8: {e}"))
            }
            mysql::Value::Int(i) => Ok(i.to_string()),
            mysql::Value::UInt(u) => Ok(u.to_string()),
            mysql::Value::Float(f) => Ok(f.to_string()),
            mysql::Value::Double(d) => Ok(d.to_string()),
            mysql::Value::Date(y, m, d, h, min, s, us) => {
                if sc.as_str() == "date" {
                    Ok(format!("{y:04}-{m:02}-{d:02}"))
                } else if *us == 0 {
                    Ok(format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}"))
                } else {
                    Ok(format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}.{us:06}"))
                }
            }
            mysql::Value::Time(neg, days, h, m, s, us) => {
                let sign = if *neg { "-" } else { "" };
                let total_h = (*days as u64) * 24 + (*h as u64);
                if *us == 0 {
                    Ok(format!("{sign}{total_h:02}:{m:02}:{s:02}"))
                } else {
                    Ok(format!("{sign}{total_h:02}:{m:02}:{s:02}.{us:06}"))
                }
            }
            mysql::Value::NULL => unreachable!(),
        }
    };
    let scalar = match sc.as_str() {
        "bool" => {
            let b = match val {
                mysql::Value::Int(i) => *i != 0,
                mysql::Value::UInt(u) => *u != 0,
                mysql::Value::Bytes(bs) => bs != b"0" && bs != b"\0",
                other => return Err(format!("expected bool from MySQL, got {other:?}")),
            };
            MysqlScalar::Bool(b)
        }
        "int" => {
            let i = match val {
                mysql::Value::Int(i) => *i,
                mysql::Value::UInt(u) => i64::try_from(*u)
                    .map_err(|_| format!("MySQL unsigned int {u} overflows i64"))?,
                mysql::Value::Bytes(bs) => String::from_utf8_lossy(bs)
                    .parse::<i64>()
                    .map_err(|e| format!("expected int from MySQL: {e}"))?,
                other => return Err(format!("expected int from MySQL, got {other:?}")),
            };
            MysqlScalar::Int(i)
        }
        "float8" => {
            let f = match val {
                mysql::Value::Double(d) => *d,
                mysql::Value::Float(f) => *f as f64,
                mysql::Value::Int(i) => *i as f64,
                mysql::Value::UInt(u) => *u as f64,
                mysql::Value::Bytes(bs) => String::from_utf8_lossy(bs)
                    .parse::<f64>()
                    .map_err(|e| format!("expected float8 from MySQL: {e}"))?,
                other => return Err(format!("expected float8 from MySQL, got {other:?}")),
            };
            MysqlScalar::Float8(f)
        }
        "blob" => match val {
            mysql::Value::Bytes(b) => MysqlScalar::Blob(b.clone()),
            other => return Err(format!("expected blob from MySQL, got {other:?}")),
        },
        "numeric" => MysqlScalar::Numeric(as_string()?),
        "datetime" => MysqlScalar::Datetime(as_string()?),
        "timestamp" => MysqlScalar::Timestamp(as_string()?),
        "date" => MysqlScalar::Date(as_string()?),
        "time" => MysqlScalar::Time(as_string()?),
        "json" => MysqlScalar::Json(as_string()?),
        _ => MysqlScalar::Text(as_string()?),
    };
    Ok(Value::Scalar(scalar))
}

fn decode_mysql_row(
    row: &mysql::Row,
    row_fields: &BTreeMap<String, Type>,
) -> Result<Value<MysqlScalar>, String> {
    let mut map = BTreeMap::new();
    for (col, ty) in row_fields {
        let idx = row
            .columns_ref()
            .iter()
            .position(|c| c.name_str() == col.as_str())
            .ok_or_else(|| format!("missing column `{col}` in MySQL result row"))?;
        let cell = row
            .as_ref(idx)
            .ok_or_else(|| format!("missing column `{col}` at index {idx} in MySQL result row"))?;
        map.insert(col.clone(), decode_mysql_cell(cell, ty)?);
    }
    Ok(Value::Record(map))
}

fn render_mysql_value_template(
    tpl: &ResultTemplate<MysqlScalar>,
    slots: &[Value<MysqlScalar>],
) -> Result<Value<MysqlScalar>, String> {
    match tpl {
        ResultTemplate::Scalar(s) => Ok(Value::Scalar(s.clone())),
        ResultTemplate::Unknown => Ok(Value::Unknown),
        ResultTemplate::Unit => Ok(Value::Unit),
        ResultTemplate::Tuple(items) => items
            .iter()
            .map(|it| render_mysql_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Tuple),
        ResultTemplate::List(items) => items
            .iter()
            .map(|it| render_mysql_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::List),
        ResultTemplate::Struct { struct_id, fields } => {
            let mut map = BTreeMap::new();
            for (k, v) in fields {
                map.insert(k.clone(), render_mysql_value_template(v, slots)?);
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
                        .map(|it| render_mysql_value_template(it, slots))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                EnumTemplatePayload::Struct(fields) => {
                    let mut map = BTreeMap::new();
                    for (k, v) in fields {
                        map.insert(k.clone(), render_mysql_value_template(v, slots)?);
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

fn seed_mysql_rows(
    conn: &mut mysql::Conn,
    table: &str,
    rows: &[Vec<(String, Value<MysqlScalar>)>],
) -> Result<(), String> {
    let tbl_sql = quote_mysql_ident(table);
    for row in rows {
        if row.is_empty() {
            conn.query_drop(format!("INSERT INTO {tbl_sql} () VALUES ()"))
                .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
            continue;
        }
        let cols: Vec<String> = row.iter().map(|(c, _)| quote_mysql_ident(c)).collect();
        let placeholders = vec!["?"; row.len()].join(", ");
        let mut params = Vec::with_capacity(row.len());
        for (_, v) in row {
            match v {
                Value::Scalar(s) => params.push(scalar_to_mysql(s)),
                Value::Unknown | Value::Unit => params.push(mysql::Value::NULL),
                other => {
                    return Err(format!(
                        "cannot bind non-scalar value `{}` in seed row",
                        rpcql_interp::format_value(other)
                    ));
                }
            }
        }
        let sql = format!(
            "INSERT INTO {tbl_sql} ({}) VALUES ({placeholders})",
            cols.join(", ")
        );
        conn.exec_drop(&sql, params)
            .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
    }
    Ok(())
}

struct MysqlTestHost<'a> {
    conn: &'a mut mysql::Conn,
}

impl TestDbHost<MysqlScalar> for MysqlTestHost<'_> {
    fn exec_query(
        &mut self,
        module: &CompiledModule,
        query_name: &str,
        args: Vec<Value<MysqlScalar>>,
    ) -> Result<Value<MysqlScalar>, String> {
        let interp = Interpreter::new(module, &MysqlRuntime);
        let eval_out = interp
            .eval_query_value(query_name, args)
            .map_err(|e| e.to_string())?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();

        let dialect: &dyn Dialect = if module.dialect == "mariadb" {
            &MariadbDialect
        } else {
            &MysqlDialect
        };
        let mut slot_results = Vec::with_capacity(eval_out.queries.len());
        for slot in &eval_out.queries {
            let SqlQuery {
                sql,
                param_bindings,
            } = dialect
                .lower_to_sql(&slot.graph, &shapes)
                .map_err(|e| e.to_string())?;
            let params = bind_mysql_params(&eval_out.params, &param_bindings)?;
            let rows: Vec<mysql::Row> = self
                .conn
                .exec(&sql, params)
                .map_err(|e| format!("MySQL error in query `{query_name}`: {e}"))?;
            let mut decoded_rows = Vec::with_capacity(rows.len());
            for row in &rows {
                decoded_rows.push(decode_mysql_row(row, &slot.row_type.fields)?);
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
        render_mysql_value_template(&eval_out.template, &slot_results)
    }

    fn exec_modify(
        &mut self,
        module: &CompiledModule,
        mod_name: &str,
        args: Vec<Value<MysqlScalar>>,
    ) -> Result<Value<MysqlScalar>, String> {
        let interp = Interpreter::new(module, &MysqlRuntime);
        let eval_out = interp
            .eval_modify(mod_name, args)
            .map_err(|e| e.to_string())?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let dialect: &dyn Dialect = if module.dialect == "mariadb" {
            &MariadbDialect
        } else {
            &MysqlDialect
        };
        let lowered = dialect
            .lower_mod_to_sql(&eval_out.plan, &shapes)
            .map_err(|e| e.to_string())?;
        let row_return = eval_out.return_type.mod_return_row();
        let Some(SqlQuery {
            sql,
            param_bindings,
        }) = lowered
        else {
            return match row_return {
                Some((RowCardinality::One, _)) => {
                    Err(format!("modify `{mod_name}` expected exactly 1 row, got 0"))
                }
                Some((RowCardinality::Optional, _)) => Ok(Value::Unknown),
                Some((RowCardinality::Many, _)) => Ok(Value::List(Vec::new())),
                None => Ok(Value::Scalar(MysqlScalar::Int(0))),
            };
        };
        if row_return.is_some() {
            return Err(format!(
                "MySQL/MariaDB does not support `RETURNING` in modify `{mod_name}`"
            ));
        }
        let params = bind_mysql_params(&eval_out.params, &param_bindings)?;
        self.conn
            .exec_drop(&sql, params)
            .map_err(|e| format!("MySQL error in modify `{mod_name}`: {e}"))?;
        Ok(Value::Scalar(MysqlScalar::Int(self.conn.affected_rows() as i64)))
    }

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<MysqlScalar>)>>,
    ) -> Result<(), String> {
        seed_mysql_rows(self.conn, table, &rows)
    }
}

fn split_sql_statements(sql: &str) -> Vec<String> {
    let mut stmts = Vec::new();
    let mut cur = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    while let Some(ch) = chars.next() {
        if in_single {
            cur.push(ch);
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            } else if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push(chars.next().unwrap());
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if in_double {
            cur.push(ch);
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_backtick {
            cur.push(ch);
            if ch == '`' {
                in_backtick = false;
            }
            continue;
        }
        if ch == '-' && chars.peek() == Some(&'-') {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '#' {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                cur.push(ch);
            }
            '"' => {
                in_double = true;
                cur.push(ch);
            }
            '`' => {
                in_backtick = true;
                cur.push(ch);
            }
            ';' => {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    stmts.push(trimmed.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        stmts.push(trimmed.to_string());
    }
    stmts
}

fn apply_mysql_db_chain(
    conn: &mut mysql::Conn,
    plan: &CompiledTestPlan,
    db_id: usize,
    interp: &Interpreter<'_, MysqlRuntime>,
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
            seed_mysql_rows(conn, &seed.table, &eval_rows)?;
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
    let interp = Interpreter::new(&plan.module, &MysqlRuntime);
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

    let opts = mysql::Opts::from_url(db_url)
        .map_err(|e| format!("invalid MySQL/MariaDB URL `{db_url}`: {e}"))?;
    let mut conn =
        mysql::Conn::new(opts).map_err(|e| format!("failed to connect to MySQL/MariaDB: {e}"))?;

    let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_db = format!("rpcql_test_{}_{seq}", std::process::id());
    let temp_db_sql = quote_mysql_ident(&temp_db);

    conn.query_drop(format!("CREATE DATABASE {temp_db_sql}"))
        .map_err(|e| format!("failed to create temporary MySQL database: {e}"))?;

    let run_res = (|| -> Result<TestSummary, String> {
        conn.query_drop(format!("USE {temp_db_sql}"))
            .map_err(|e| format!("failed to select temporary MySQL database: {e}"))?;
        conn.query_drop("SET FOREIGN_KEY_CHECKS = 1")
            .map_err(|e| format!("failed to enable FOREIGN_KEY_CHECKS: {e}"))?;
        for stmt in split_sql_statements(ddl_sql) {
            conn.query_drop(&stmt)
                .map_err(|e| format!("failed to apply schema DDL on MySQL:\n{stmt}\n{e}"))?;
        }

        let mut by_db: BTreeMap<Option<usize>, Vec<usize>> = BTreeMap::new();
        for (idx, db_id, _, _, _) in &planned_cases {
            by_db.entry(*db_id).or_default().push(*idx);
        }
        let mut outcomes_by_idx: HashMap<usize, TestCaseOutcome> = HashMap::new();
        let mut passed = 0usize;
        let mut failed = 0usize;

        for (db_id, indices) in by_db {
            conn.query_drop("START TRANSACTION")
                .map_err(|e| format!("failed to start transaction: {e}"))?;
            if let Some(id) = db_id
                && let Err(e) = apply_mysql_db_chain(&mut conn, plan, id, &interp)
            {
                let _ = conn.query_drop("ROLLBACK");
                return Err(e);
            }
            for idx in indices {
                let (_, _, test, ref full_name, ref args) = planned_cases[idx];
                conn.query_drop("SAVEPOINT rpcql_case")
                    .map_err(|e| format!("failed to start case savepoint: {e}"))?;
                let mut host = MysqlTestHost { conn: &mut conn };
                let res = interp.eval_test(test, args.clone(), &mut host);
                let _ = conn.query_drop("ROLLBACK TO SAVEPOINT rpcql_case");
                let _ = conn.query_drop("RELEASE SAVEPOINT rpcql_case");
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
            let _ = conn.query_drop("ROLLBACK");
        }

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
    })();

    let _ = conn.query_drop(format!("DROP DATABASE IF EXISTS {temp_db_sql}"));
    run_res
}

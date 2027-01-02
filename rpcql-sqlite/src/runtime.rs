use crate::dialect::{introspect_connection, SqliteDialect};
use rpcql_core::{
    BinOp, CompiledModule, Dialect, DialectError, HostRuntime, Literal, ParamBinding, ParamShape,
    ParamValue, RowCardinality, SchemaMismatchError, SqlQuery, Type, UnOp, FORMAT_VERSION,
};
use rpcql_interp::{
    Budgets, EnumTemplatePayload, Interpreter, ResultTemplate, RuntimeError, Value,
};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum SqliteScalar {
    Bool(bool),
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<&SqliteScalar> for rusqlite::types::Value {
    fn from(s: &SqliteScalar) -> Self {
        match s {
            SqliteScalar::Bool(b) => rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
            SqliteScalar::Int(i) => rusqlite::types::Value::Integer(*i),
            SqliteScalar::Real(f) => rusqlite::types::Value::Real(*f),
            SqliteScalar::Text(t) => rusqlite::types::Value::Text(t.clone()),
            SqliteScalar::Blob(b) => rusqlite::types::Value::Blob(b.clone()),
        }
    }
}

/// `HostRuntime` implementation for SQLite scalar types.
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteRuntime;

impl HostRuntime for SqliteRuntime {
    type Scalar = SqliteScalar;

    fn from_literal(&self, lit: &Literal) -> Result<Self::Scalar, String> {
        match lit {
            Literal::Bool(b) => Ok(SqliteScalar::Bool(*b)),
            Literal::Int(i) => Ok(SqliteScalar::Int(*i)),
            Literal::Float(f) => Ok(SqliteScalar::Real(*f)),
            Literal::String(s) => Ok(SqliteScalar::Text(s.clone())),
            Literal::Unknown | Literal::Unit => Err("not a scalar literal".to_string()),
        }
    }

    fn as_bool(&self, val: &Self::Scalar) -> Option<bool> {
        match val {
            SqliteScalar::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_int(&self, val: &Self::Scalar) -> Option<i64> {
        match val {
            SqliteScalar::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn eval_unop(&self, op: UnOp, val: &Self::Scalar) -> Result<Self::Scalar, String> {
        match (op, val) {
            (UnOp::Neg, SqliteScalar::Int(i)) => i
                .checked_neg()
                .map(SqliteScalar::Int)
                .ok_or_else(|| "integer overflow".to_string()),
            (UnOp::Neg, SqliteScalar::Real(f)) => Ok(SqliteScalar::Real(-f)),
            _ => Err(format!("unsupported unary op {op} on {val:?}")),
        }
    }

    fn eval_binop(
        &self,
        op: BinOp,
        left: &Self::Scalar,
        right: &Self::Scalar,
    ) -> Result<Self::Scalar, String> {
        match (left, right) {
            (SqliteScalar::Int(a), SqliteScalar::Int(b)) => {
                let r = match op {
                    BinOp::Add => a.checked_add(*b).ok_or("integer overflow")?,
                    BinOp::Sub => a.checked_sub(*b).ok_or("integer overflow")?,
                    BinOp::Mul => a.checked_mul(*b).ok_or("integer overflow")?,
                    BinOp::Div => {
                        if *b == 0 {
                            return Err("division by zero".to_string());
                        }
                        a.checked_div(*b).ok_or("integer overflow")?
                    }
                    BinOp::Mod => {
                        if *b == 0 {
                            return Err("division by zero".to_string());
                        }
                        a.checked_rem(*b).ok_or("integer overflow")?
                    }
                    _ => return Err(format!("unsupported int op {op}")),
                };
                Ok(SqliteScalar::Int(r))
            }
            (SqliteScalar::Real(a), SqliteScalar::Real(b)) => {
                let r = match op {
                    BinOp::Add => a + b,
                    BinOp::Sub => a - b,
                    BinOp::Mul => a * b,
                    BinOp::Div => {
                        if *b == 0.0 {
                            return Err("division by zero".to_string());
                        }
                        a / b
                    }
                    BinOp::Mod => {
                        if *b == 0.0 {
                            return Err("division by zero".to_string());
                        }
                        a % b
                    }
                    _ => return Err(format!("unsupported real op {op}")),
                };
                Ok(SqliteScalar::Real(r))
            }
            _ => Err(format!("unsupported binop {op} on {left:?} and {right:?}")),
        }
    }

    fn cmp_scalar(&self, left: &Self::Scalar, right: &Self::Scalar) -> Result<Ordering, String> {
        match (left, right) {
            (SqliteScalar::Bool(a), SqliteScalar::Bool(b)) => Ok(a.cmp(b)),
            (SqliteScalar::Int(a), SqliteScalar::Int(b)) => Ok(a.cmp(b)),
            (SqliteScalar::Real(a), SqliteScalar::Real(b)) => a
                .partial_cmp(b)
                .ok_or_else(|| "cannot compare NaN".to_string()),
            (SqliteScalar::Text(a), SqliteScalar::Text(b)) => Ok(a.cmp(b)),
            (SqliteScalar::Blob(a), SqliteScalar::Blob(b)) => Ok(a.cmp(b)),
            _ => Err(format!("cannot compare {left:?} and {right:?}")),
        }
    }

    fn eval_cast(
        &self,
        val: &Self::Scalar,
        to: &rpcql_core::ScalarType,
    ) -> Result<Self::Scalar, String> {
        match (val, to.as_str()) {
            (SqliteScalar::Bool(b), "bool") => Ok(SqliteScalar::Bool(*b)),
            (SqliteScalar::Int(i), "int") => Ok(SqliteScalar::Int(*i)),
            (SqliteScalar::Real(r), "real") => Ok(SqliteScalar::Real(*r)),
            (SqliteScalar::Text(t), "text") => Ok(SqliteScalar::Text(t.clone())),
            (SqliteScalar::Blob(b), "blob") => Ok(SqliteScalar::Blob(b.clone())),
            (SqliteScalar::Bool(b), "int") => Ok(SqliteScalar::Int(i64::from(*b))),
            (SqliteScalar::Real(r), "int") => {
                if !r.is_finite() {
                    return Err(format!("cannot cast non-finite `{r}` to `int`"));
                }
                // `i64::MIN` (-2^63) is exact in `f64`; `-(i64::MIN as f64)` is 2^63 (first out-of-range value).
                if *r < (i64::MIN as f64) || *r >= -(i64::MIN as f64) {
                    return Err(format!("cannot cast out-of-range `{r}` to `int`"));
                }
                Ok(SqliteScalar::Int(*r as i64))
            }
            (SqliteScalar::Text(t), "int") => t
                .trim()
                .parse::<i64>()
                .map(SqliteScalar::Int)
                .map_err(|e| format!("cannot cast `{t}` to `int`: {e}")),
            (SqliteScalar::Blob(b), "int") => {
                let s = std::str::from_utf8(b)
                    .map_err(|e| format!("cannot cast blob to `int`: {e}"))?;
                s.trim()
                    .parse::<i64>()
                    .map(SqliteScalar::Int)
                    .map_err(|e| format!("cannot cast blob `{s}` to `int`: {e}"))
            }
            (SqliteScalar::Bool(b), "real") => Ok(SqliteScalar::Real(if *b { 1.0 } else { 0.0 })),
            (SqliteScalar::Int(i), "real") => Ok(SqliteScalar::Real(*i as f64)),
            (SqliteScalar::Text(t), "real") => t
                .trim()
                .parse::<f64>()
                .map(SqliteScalar::Real)
                .map_err(|e| format!("cannot cast `{t}` to `real`: {e}")),
            (SqliteScalar::Blob(b), "real") => {
                let s = std::str::from_utf8(b)
                    .map_err(|e| format!("cannot cast blob to `real`: {e}"))?;
                s.trim()
                    .parse::<f64>()
                    .map(SqliteScalar::Real)
                    .map_err(|e| format!("cannot cast blob `{s}` to `real`: {e}"))
            }
            (SqliteScalar::Int(i), "bool") => Ok(SqliteScalar::Bool(*i != 0)),
            (SqliteScalar::Real(r), "bool") => Ok(SqliteScalar::Bool(*r != 0.0)),
            (SqliteScalar::Text(t), "bool") => parse_sqlite_bool(t).map(SqliteScalar::Bool),
            (SqliteScalar::Blob(b), "bool") => {
                let s = std::str::from_utf8(b)
                    .map_err(|e| format!("cannot cast blob to `bool`: {e}"))?;
                parse_sqlite_bool(s)
                    .map(SqliteScalar::Bool)
                    .map_err(|_| format!("cannot cast blob `{s}` to `bool`"))
            }
            (SqliteScalar::Bool(b), "text") => {
                Ok(SqliteScalar::Text(if *b { "1" } else { "0" }.to_string()))
            }
            (SqliteScalar::Int(i), "text") => Ok(SqliteScalar::Text(i.to_string())),
            (SqliteScalar::Real(r), "text") => Ok(SqliteScalar::Text(format_sqlite_real(*r))),
            (SqliteScalar::Blob(b), "text") => String::from_utf8(b.clone())
                .map(SqliteScalar::Text)
                .map_err(|e| format!("cannot cast blob to `text`: {e}")),
            (SqliteScalar::Bool(b), "blob") => {
                Ok(SqliteScalar::Blob(if *b { b"1" } else { b"0" }.to_vec()))
            }
            (SqliteScalar::Int(i), "blob") => Ok(SqliteScalar::Blob(i.to_string().into_bytes())),
            (SqliteScalar::Real(r), "blob") => {
                Ok(SqliteScalar::Blob(format_sqlite_real(*r).into_bytes()))
            }
            (SqliteScalar::Text(t), "blob") => Ok(SqliteScalar::Blob(t.as_bytes().to_vec())),
            _ => Err(format!("cannot cast {val:?} to `{to}`")),
        }
    }
}

fn parse_sqlite_bool(t: &str) -> Result<bool, String> {
    match t.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!("cannot cast `{t}` to `bool`")),
    }
}

fn format_sqlite_real(r: f64) -> String {
    if r == 0.0 {
        return "0.0".to_string();
    }
    if r.is_infinite() {
        return if r.is_sign_positive() {
            "Inf".to_string()
        } else {
            "-Inf".to_string()
        };
    }
    if r.is_nan() {
        return "NaN".to_string();
    }
    let s = r.to_string();
    if s.contains('.') {
        s
    } else {
        format!("{s}.0")
    }
}

#[derive(Debug)]
pub enum SqliteError {
    Module(String),
    Schema(SchemaMismatchError),
    Runtime(RuntimeError),
    Dialect(DialectError),
    Sqlite(rusqlite::Error),
    Decode(String),
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Module(msg) => write!(f, "module error: {msg}"),
            Self::Schema(e) => write!(f, "{e}"),
            Self::Runtime(e) => write!(f, "script error: {e}"),
            Self::Dialect(e) => write!(f, "sql lowering error: {e}"),
            Self::Sqlite(e) => write!(f, "sqlite error: {e}"),
            Self::Decode(msg) => write!(f, "row decode error: {msg}"),
        }
    }
}

impl std::error::Error for SqliteError {}

impl From<RuntimeError> for SqliteError {
    fn from(e: RuntimeError) -> Self {
        Self::Runtime(e)
    }
}

impl From<DialectError> for SqliteError {
    fn from(e: DialectError) -> Self {
        Self::Dialect(e)
    }
}

impl From<rusqlite::Error> for SqliteError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

pub type SqliteRow = BTreeMap<String, Value<SqliteScalar>>;

#[derive(Debug, Clone, PartialEq)]
pub struct QueryExecution {
    pub sql: String,
    pub rows: Vec<SqliteRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModExecution {
    Count { sql: Option<String>, affected: i64 },
    Rows { sql: Option<String>, rows: Vec<SqliteRow> },
}

/// Executes compiled `rpcql` queries against a `rusqlite::Connection`.
pub struct SqliteRunner<'a> {
    conn: &'a rusqlite::Connection,
    budgets: Budgets,
    verified_hashes: RefCell<HashSet<String>>,
}

impl<'a> SqliteRunner<'a> {
    pub fn new(conn: &'a rusqlite::Connection) -> Self {
        Self {
            conn,
            budgets: Budgets::default(),
            verified_hashes: RefCell::new(HashSet::new()),
        }
    }

    pub fn with_budgets(mut self, budgets: Budgets) -> Self {
        self.budgets = budgets;
        self
    }

    /// Verifies `module`'s format version, dialect, and `referenced_schema` against the open
    /// SQLite connection, bypassing and updating the per-runner cache.
    pub fn verify_schema(&self, module: &CompiledModule) -> Result<(), SqliteError> {
        check_module_header(module)?;
        let hash = module
            .content_hash()
            .map_err(|e| SqliteError::Module(format!("failed to hash module: {e}")))?;
        let actual = introspect_connection(self.conn)?;
        match module.referenced_schema.verify_against(&actual) {
            Ok(()) => {
                self.verified_hashes.borrow_mut().insert(hash);
                Ok(())
            }
            Err(err) => {
                self.verified_hashes.borrow_mut().remove(&hash);
                Err(SqliteError::Schema(err))
            }
        }
    }

    pub(crate) fn mark_verified_hash(&self, hash: &str) {
        self.verified_hashes.borrow_mut().insert(hash.to_string());
    }

    fn ensure_verified(&self, module: &CompiledModule) -> Result<(), SqliteError> {
        check_module_header(module)?;
        let hash = module
            .content_hash()
            .map_err(|e| SqliteError::Module(format!("failed to hash module: {e}")))?;
        if self.verified_hashes.borrow().contains(&hash) {
            return Ok(());
        }
        let actual = introspect_connection(self.conn)?;
        module
            .referenced_schema
            .verify_against(&actual)
            .map_err(SqliteError::Schema)?;
        self.verified_hashes.borrow_mut().insert(hash);
        Ok(())
    }

    pub fn execute(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<Vec<SqliteRow>, SqliteError> {
        Ok(self.execute_with_sql(module, query, args)?.rows)
    }

    pub fn execute_with_sql(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<QueryExecution, SqliteError> {
        self.ensure_verified(module)?;
        let interp = Interpreter::new(module, &SqliteRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_query(query, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let SqlQuery {
            sql,
            param_bindings,
        } = SqliteDialect.lower_to_sql(&eval_out.graph, &shapes)?;

        let mut bound_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(param_bindings.len());
        for binding in param_bindings {
            let sv = match binding {
                ParamBinding::Whole(idx) => match &eval_out.params[idx] {
                    ParamValue::Scalar(s) => rusqlite::types::Value::from(s),
                    ParamValue::Unknown => rusqlite::types::Value::Null,
                    ParamValue::List(_) => {
                        return Err(SqliteError::Dialect(DialectError(
                            "unexpected whole list param in SQLite".to_string(),
                        )));
                    }
                },
                ParamBinding::ListElem { param, index } => match &eval_out.params[param] {
                    ParamValue::List(items) => match &items[index] {
                        Some(s) => rusqlite::types::Value::from(s),
                        None => rusqlite::types::Value::Null,
                    },
                    _ => {
                        return Err(SqliteError::Dialect(DialectError(
                            "expected list param for ListElem binding".to_string(),
                        )));
                    }
                },
            };
            bound_vals.push(sv);
        }

        let col_specs: Vec<(String, Type)> = match &eval_out.return_type {
            Type::Rel(inner) => match inner.as_ref() {
                Type::Record(r) => r.fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };

        let rows = query_rows(self.conn, &sql, &bound_vals, &col_specs)?;
        Ok(QueryExecution { sql, rows })
    }

    /// Executes any `query` entry point (including `First<R>`, `One<R>`, scalars, `Maybe`,
    /// structs, enums, tuples, and lists) by running embedded queries in declaration/index order
    /// and materializing the result as JSON.
    pub fn execute_value(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<serde_json::Value, SqliteError> {
        Ok(self.execute_value_with_sql(module, query, args)?.1)
    }

    /// Same as [`Self::execute_value`], also returning the SQL strings executed in order.
    pub fn execute_value_with_sql(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<(Vec<String>, serde_json::Value), SqliteError> {
        self.ensure_verified(module)?;
        let interp = Interpreter::new(module, &SqliteRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_query_value(query, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();

        let mut executed_sql = Vec::with_capacity(eval_out.queries.len());
        let mut slot_results = Vec::with_capacity(eval_out.queries.len());
        for slot in &eval_out.queries {
            let SqlQuery {
                sql,
                param_bindings,
            } = SqliteDialect.lower_to_sql(&slot.graph, &shapes)?;
            let bound_vals = bind_params(&eval_out.params, &param_bindings)?;
            let col_specs: Vec<(String, Type)> = slot
                .row_type
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rows = query_rows(self.conn, &sql, &bound_vals, &col_specs)?;
            let json_rows: Vec<serde_json::Value> =
                rows.into_iter().map(sqlite_row_to_json).collect();
            let materialized = apply_cardinality(query, slot.cardinality, json_rows)?;
            executed_sql.push(sql);
            slot_results.push(materialized);
        }

        let value = render_sqlite_template(&eval_out.template, &slot_results)?;
        Ok((executed_sql, value))
    }

    /// Executes any `query` entry point and returns the typed materialized [`Value<SqliteScalar>`]
    /// (used by `rpcql test` so assertions compare lossless runtime values).
    pub fn execute_value_typed(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<Value<SqliteScalar>, SqliteError> {
        self.ensure_verified(module)?;
        let interp = Interpreter::new(module, &SqliteRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_query_value(query, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();

        let mut slot_results = Vec::with_capacity(eval_out.queries.len());
        for slot in &eval_out.queries {
            let SqlQuery {
                sql,
                param_bindings,
            } = SqliteDialect.lower_to_sql(&slot.graph, &shapes)?;
            let bound_vals = bind_params(&eval_out.params, &param_bindings)?;
            let col_specs: Vec<(String, Type)> = slot
                .row_type
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rows: Vec<Value<SqliteScalar>> = query_rows(self.conn, &sql, &bound_vals, &col_specs)?
                .into_iter()
                .map(Value::Record)
                .collect();
            let materialized = match slot.cardinality {
                RowCardinality::Many => Value::List(rows),
                RowCardinality::Optional => rows.into_iter().next().unwrap_or(Value::Unknown),
                RowCardinality::One => match rows.len() {
                    0 => {
                        return Err(SqliteError::Module(format!(
                            "query `{query}`: `one()` expected exactly 1 row, got 0"
                        )));
                    }
                    1 => rows.into_iter().next().unwrap(),
                    _ => {
                        return Err(SqliteError::Module(format!(
                            "query `{query}`: `one()` expected exactly 1 row, got more than 1"
                        )));
                    }
                },
            };
            slot_results.push(materialized);
        }
        render_sqlite_value_template(&eval_out.template, &slot_results)
    }

    /// Executes a `modify` entry point returning the affected-row count (`mod int`).
    pub fn execute_mod_count(
        &self,
        module: &CompiledModule,
        modify: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<i64, SqliteError> {
        match self.execute_mod_with_sql(module, modify, args)? {
            ModExecution::Count { affected, .. } => Ok(affected),
            ModExecution::Rows { rows, .. } => Ok(rows.len() as i64),
        }
    }

    /// Executes a `modify` entry point returning `RETURNING` rows (`mod rel R`, `mod First<R>`, or
    /// `mod One<R>`), enforcing cardinality on the returned rows (0..=1 for `First`, exactly 1 or
    /// error for `One`).
    pub fn execute_mod_rows(
        &self,
        module: &CompiledModule,
        modify: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<Vec<SqliteRow>, SqliteError> {
        match self.execute_mod_with_sql(module, modify, args)? {
            ModExecution::Rows { rows, .. } => Ok(rows),
            ModExecution::Count { .. } => Err(SqliteError::Module(format!(
                "modify `{modify}` returns a count, not rows"
            ))),
        }
    }

    pub fn execute_mod_with_sql(
        &self,
        module: &CompiledModule,
        modify: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<ModExecution, SqliteError> {
        self.ensure_verified(module)?;
        let interp = Interpreter::new(module, &SqliteRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_modify(modify, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let lowered = SqliteDialect.lower_mod_to_sql(&eval_out.plan, &shapes)?;

        let row_return = eval_out.return_type.mod_return_row();
        let Some(SqlQuery {
            sql,
            param_bindings,
        }) = lowered
        else {
            return match row_return {
                Some((RowCardinality::One, _)) => Err(SqliteError::Module(format!(
                    "modify `{modify}` expected exactly 1 row, got 0"
                ))),
                Some((RowCardinality::Many | RowCardinality::Optional, _)) => {
                    Ok(ModExecution::Rows {
                        sql: None,
                        rows: Vec::new(),
                    })
                }
                None => Ok(ModExecution::Count {
                    sql: None,
                    affected: 0,
                }),
            };
        };

        let bound_vals = bind_params(&eval_out.params, &param_bindings)?;
        if let Some((cardinality, row_ty)) = row_return {
            let col_specs: Vec<(String, Type)> = match row_ty {
                Type::Record(r) => {
                    r.fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                }
                _ => Vec::new(),
            };
            let rows = match cardinality {
                RowCardinality::Many => query_rows(self.conn, &sql, &bound_vals, &col_specs)?,
                RowCardinality::Optional => {
                    // Drain all returned rows so the DML runs to completion before truncating.
                    let mut rows = query_rows(self.conn, &sql, &bound_vals, &col_specs)?;
                    rows.truncate(1);
                    rows
                }
                RowCardinality::One => {
                    self.conn.execute_batch("SAVEPOINT rpcql_mod_one;")?;
                    let res =
                        query_rows(self.conn, &sql, &bound_vals, &col_specs).and_then(|rows| {
                            if rows.len() == 1 {
                                Ok(rows)
                            } else {
                                Err(SqliteError::Module(format!(
                                    "modify `{modify}` expected exactly 1 row, got {}",
                                    rows.len()
                                )))
                            }
                        });
                    match res {
                        Ok(rows) => {
                            if let Err(release_err) =
                                self.conn.execute_batch("RELEASE SAVEPOINT rpcql_mod_one;")
                            {
                                let _ = self.conn.execute_batch(
                                    "ROLLBACK TO SAVEPOINT rpcql_mod_one; RELEASE SAVEPOINT rpcql_mod_one;",
                                );
                                return Err(release_err.into());
                            }
                            rows
                        }
                        Err(err) => {
                            let _ = self.conn.execute_batch(
                                "ROLLBACK TO SAVEPOINT rpcql_mod_one; RELEASE SAVEPOINT rpcql_mod_one;",
                            );
                            return Err(err);
                        }
                    }
                }
            };
            Ok(ModExecution::Rows {
                sql: Some(sql),
                rows,
            })
        } else {
            let affected = self
                .conn
                .execute(&sql, rusqlite::params_from_iter(bound_vals.iter()))?
                as i64;
            Ok(ModExecution::Count {
                sql: Some(sql),
                affected,
            })
        }
    }
}

fn bind_params(
    params: &[ParamValue<SqliteScalar>],
    bindings: &[ParamBinding],
) -> Result<Vec<rusqlite::types::Value>, SqliteError> {
    let mut bound_vals = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let sv = match binding {
            ParamBinding::Whole(idx) => match &params[*idx] {
                ParamValue::Scalar(s) => rusqlite::types::Value::from(s),
                ParamValue::Unknown => rusqlite::types::Value::Null,
                ParamValue::List(_) => {
                    return Err(SqliteError::Dialect(DialectError(
                        "unexpected whole list param in SQLite".to_string(),
                    )));
                }
            },
            ParamBinding::ListElem { param, index } => match &params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => rusqlite::types::Value::from(s),
                    None => rusqlite::types::Value::Null,
                },
                _ => {
                    return Err(SqliteError::Dialect(DialectError(
                        "expected list param for ListElem binding".to_string(),
                    )));
                }
            },
        };
        bound_vals.push(sv);
    }
    Ok(bound_vals)
}

fn query_rows(
    conn: &rusqlite::Connection,
    sql: &str,
    bound_vals: &[rusqlite::types::Value],
    col_specs: &[(String, Type)],
) -> Result<Vec<SqliteRow>, SqliteError> {
    let mut stmt = conn.prepare(sql)?;
    let mapped = stmt.query_map(rusqlite::params_from_iter(bound_vals.iter()), |row| {
        let mut out = Vec::with_capacity(col_specs.len());
        for (i, (_, ty)) in col_specs.iter().enumerate() {
            let raw: rusqlite::types::Value = row.get(i)?;
            out.push((raw, ty.clone()));
        }
        Ok(out)
    })?;

    let mut rows = Vec::new();
    for item in mapped {
        let raw_cols = item?;
        let mut rec = BTreeMap::new();
        for ((name, _), (raw, ty)) in col_specs.iter().zip(raw_cols.into_iter()) {
            let val = decode_value(raw, &ty)?;
            rec.insert(name.clone(), val);
        }
        rows.push(rec);
    }
    Ok(rows)
}

fn check_module_header(module: &CompiledModule) -> Result<(), SqliteError> {
    if module.format_version != FORMAT_VERSION {
        return Err(SqliteError::Module(format!(
            "module format_version {} does not match runtime {FORMAT_VERSION}",
            module.format_version
        )));
    }
    if module.dialect != "sqlite" {
        return Err(SqliteError::Module(format!(
            "module targets dialect `{}`, expected `sqlite`",
            module.dialect
        )));
    }
    Ok(())
}

fn decode_value(raw: rusqlite::types::Value, expected: &Type) -> Result<Value<SqliteScalar>, SqliteError> {
    if matches!(raw, rusqlite::types::Value::Null) {
        if expected.is_maybe() {
            return Ok(Value::Unknown);
        }
        return Err(SqliteError::Decode(format!(
            "unexpected NULL for non-nullable `{expected}`"
        )));
    }
    let base = expected.unwrap_maybe();
    let scalar = match (base, raw) {
        (Type::Scalar(s), rusqlite::types::Value::Integer(i)) if s.as_str() == "bool" => {
            SqliteScalar::Bool(i != 0)
        }
        (Type::Scalar(s), rusqlite::types::Value::Integer(i)) if s.as_str() == "int" => SqliteScalar::Int(i),
        (Type::Scalar(s), rusqlite::types::Value::Integer(i)) if s.as_str() == "real" => {
            SqliteScalar::Real(i as f64)
        }
        (Type::Scalar(s), rusqlite::types::Value::Real(f)) if s.as_str() == "real" => SqliteScalar::Real(f),
        (Type::Scalar(s), rusqlite::types::Value::Text(t)) if s.as_str() == "text" => SqliteScalar::Text(t),
        (Type::Scalar(s), rusqlite::types::Value::Blob(b)) if s.as_str() == "blob" => SqliteScalar::Blob(b),
        (_, other) => {
            return Err(SqliteError::Decode(format!(
                "cannot decode sqlite value {other:?} as `{expected}`"
            )));
        }
    };
    Ok(Value::Scalar(scalar))
}

fn sqlite_scalar_to_json(scalar: &SqliteScalar) -> serde_json::Value {
    match scalar {
        SqliteScalar::Bool(b) => serde_json::Value::Bool(*b),
        SqliteScalar::Int(i) => serde_json::Value::Number((*i).into()),
        SqliteScalar::Real(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqliteScalar::Text(t) => serde_json::Value::String(t.clone()),
        SqliteScalar::Blob(b) => serde_json::Value::String(crate::ffi::encode_base64(b)),
    }
}

fn sqlite_row_to_json(row: SqliteRow) -> serde_json::Value {
    let mut obj = serde_json::Map::with_capacity(row.len());
    for (k, v) in row {
        let jv = match v {
            Value::Scalar(s) => sqlite_scalar_to_json(&s),
            _ => serde_json::Value::Null,
        };
        obj.insert(k, jv);
    }
    serde_json::Value::Object(obj)
}

fn apply_cardinality(
    query: &str,
    cardinality: RowCardinality,
    mut rows: Vec<serde_json::Value>,
) -> Result<serde_json::Value, SqliteError> {
    match cardinality {
        RowCardinality::Many => Ok(serde_json::Value::Array(rows)),
        RowCardinality::Optional => Ok(if rows.is_empty() {
            serde_json::Value::Null
        } else {
            rows.swap_remove(0)
        }),
        RowCardinality::One => match rows.len() {
            0 => Err(SqliteError::Decode(format!(
                "query `{query}`: `one()` expected exactly 1 row, got 0"
            ))),
            1 => Ok(rows.swap_remove(0)),
            _ => Err(SqliteError::Decode(format!(
                "query `{query}`: `one()` expected exactly 1 row, got more than 1"
            ))),
        },
    }
}

fn render_sqlite_template(
    tpl: &ResultTemplate<SqliteScalar>,
    slots: &[serde_json::Value],
) -> Result<serde_json::Value, SqliteError> {
    match tpl {
        ResultTemplate::Scalar(s) => Ok(sqlite_scalar_to_json(s)),
        ResultTemplate::Unknown | ResultTemplate::Unit => Ok(serde_json::Value::Null),
        ResultTemplate::Tuple(items) | ResultTemplate::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(render_sqlite_template(item, slots)?);
            }
            Ok(serde_json::Value::Array(out))
        }
        ResultTemplate::Struct { fields, .. } => {
            let mut obj = serde_json::Map::with_capacity(fields.len());
            for (k, v) in fields {
                obj.insert(k.clone(), render_sqlite_template(v, slots)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        ResultTemplate::Enum {
            variant, payload, ..
        } => match payload {
            EnumTemplatePayload::Unit => Ok(serde_json::Value::String(variant.clone())),
            EnumTemplatePayload::Tuple(items) => {
                let inner = if items.len() == 1 {
                    render_sqlite_template(&items[0], slots)?
                } else {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(render_sqlite_template(item, slots)?);
                    }
                    serde_json::Value::Array(out)
                };
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), inner);
                Ok(serde_json::Value::Object(obj))
            }
            EnumTemplatePayload::Struct(fields) => {
                let mut inner = serde_json::Map::with_capacity(fields.len());
                for (k, v) in fields {
                    inner.insert(k.clone(), render_sqlite_template(v, slots)?);
                }
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), serde_json::Value::Object(inner));
                Ok(serde_json::Value::Object(obj))
            }
        },
        ResultTemplate::Query(idx) => slots.get(*idx).cloned().ok_or_else(|| {
            SqliteError::Decode(format!("missing materialized result for query slot {idx}"))
        }),
    }
}

fn render_sqlite_value_template(
    tpl: &ResultTemplate<SqliteScalar>,
    slots: &[Value<SqliteScalar>],
) -> Result<Value<SqliteScalar>, SqliteError> {
    match tpl {
        ResultTemplate::Scalar(s) => Ok(Value::Scalar(s.clone())),
        ResultTemplate::Unknown => Ok(Value::Unknown),
        ResultTemplate::Unit => Ok(Value::Unit),
        ResultTemplate::Tuple(items) => items
            .iter()
            .map(|it| render_sqlite_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Tuple),
        ResultTemplate::List(items) => items
            .iter()
            .map(|it| render_sqlite_value_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::List),
        ResultTemplate::Struct { struct_id, fields } => {
            let mut map = BTreeMap::new();
            for (k, v) in fields {
                map.insert(k.clone(), render_sqlite_value_template(v, slots)?);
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
                EnumTemplatePayload::Unit => rpcql_interp::EnumPayload::Unit,
                EnumTemplatePayload::Tuple(items) => rpcql_interp::EnumPayload::Tuple(
                    items
                        .iter()
                        .map(|it| render_sqlite_value_template(it, slots))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                EnumTemplatePayload::Struct(fields) => {
                    let mut map = BTreeMap::new();
                    for (k, v) in fields {
                        map.insert(k.clone(), render_sqlite_value_template(v, slots)?);
                    }
                    rpcql_interp::EnumPayload::Struct(map)
                }
            };
            Ok(Value::Enum {
                enum_id: *enum_id,
                variant: variant.clone(),
                payload: p,
            })
        }
        ResultTemplate::Query(idx) => slots.get(*idx).cloned().ok_or_else(|| {
            SqliteError::Decode(format!("missing materialized result for query slot {idx}"))
        }),
    }
}

pub use rpcql_core::{TestCaseOutcome, TestSummary};

struct SqliteTestHost<'a> {
    runner: SqliteRunner<'a>,
}

impl rpcql_interp::TestDbHost<SqliteScalar> for SqliteTestHost<'_> {
    fn exec_query(
        &mut self,
        module: &CompiledModule,
        query_name: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<Value<SqliteScalar>, String> {
        self.runner
            .execute_value_typed(module, query_name, args)
            .map_err(|e| e.to_string())
    }

    fn exec_modify(
        &mut self,
        module: &CompiledModule,
        mod_name: &str,
        args: Vec<Value<SqliteScalar>>,
    ) -> Result<Value<SqliteScalar>, String> {
        let cardinality = module
            .modifications
            .iter()
            .find(|m| m.name == mod_name)
            .and_then(|m| m.return_type.mod_return_row())
            .map(|(c, _)| c);
        match self.runner.execute_mod_with_sql(module, mod_name, args) {
            Ok(ModExecution::Count { affected, .. }) => Ok(Value::Scalar(SqliteScalar::Int(affected))),
            Ok(ModExecution::Rows { rows, .. }) => {
                let mut vals = rows.into_iter().map(Value::Record);
                match cardinality {
                    Some(RowCardinality::Optional) => Ok(vals.next().unwrap_or(Value::Unknown)),
                    Some(RowCardinality::One) => vals.next().ok_or_else(|| {
                        format!("modify `{mod_name}` expected exactly 1 row, got 0")
                    }),
                    Some(RowCardinality::Many) | None => Ok(Value::List(vals.collect())),
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<SqliteScalar>)>>,
    ) -> Result<(), String> {
        seed_sqlite_rows(self.runner.conn, table, &rows)
    }
}

fn quote_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn value_to_sqlite(val: &Value<SqliteScalar>) -> Result<rusqlite::types::Value, String> {
    match val {
        Value::Scalar(s) => Ok(rusqlite::types::Value::from(s)),
        Value::Unknown | Value::Unit => Ok(rusqlite::types::Value::Null),
        other => Err(format!(
            "cannot bind non-scalar value `{}` in seed row",
            rpcql_interp::format_value(other)
        )),
    }
}

fn seed_sqlite_rows(
    conn: &rusqlite::Connection,
    table: &str,
    rows: &[Vec<(String, Value<SqliteScalar>)>],
) -> Result<(), String> {
    let tbl_sql = quote_sqlite_ident(table);
    for row in rows {
        if row.is_empty() {
            conn.execute(&format!("INSERT INTO {tbl_sql} DEFAULT VALUES"), [])
                .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
            continue;
        }
        let cols: Vec<String> = row.iter().map(|(c, _)| quote_sqlite_ident(c)).collect();
        let placeholders = vec!["?"; row.len()].join(", ");
        let mut params = Vec::with_capacity(row.len());
        for (_, v) in row {
            params.push(value_to_sqlite(v)?);
        }
        let sql = format!(
            "INSERT INTO {tbl_sql} ({}) VALUES ({placeholders})",
            cols.join(", ")
        );
        conn.execute(&sql, rusqlite::params_from_iter(params.iter()))
            .map_err(|e| format!("failed to seed `{table}`: {e}"))?;
    }
    Ok(())
}

fn apply_db_chain(
    conn: &rusqlite::Connection,
    plan: &rpcql_core::CompiledTestPlan,
    db_id: usize,
    interp: &Interpreter<'_, SqliteRuntime>,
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
            seed_sqlite_rows(conn, &seed.table, &eval_rows)?;
        }
    }
    Ok(())
}

/// Runs all compiled test suites against isolated in-memory SQLite databases initialized with
/// `ddl_sql` (with `PRAGMA foreign_keys = ON` and a `SAVEPOINT` rollback around every test case).
pub fn run_test_plan(
    plan: &rpcql_core::CompiledTestPlan,
    ddl_sql: &str,
    filter: Option<&str>,
) -> Result<TestSummary, String> {
    let interp = Interpreter::new(&plan.module, &SqliteRuntime);
    let mut db_conns: HashMap<Option<usize>, rusqlite::Connection> = HashMap::new();
    let mut summary = TestSummary::default();

    for suite in &plan.suites {
        let suite_prefix = if suite.module.is_empty() {
            suite.name.clone()
        } else {
            format!("{}::{}", suite.module.join("::"), suite.name)
        };
        for test in &suite.tests {
            let mut cases: Vec<(String, Vec<Value<SqliteScalar>>)> = Vec::new();
            if test.cases.is_empty() {
                let full_name = format!("{suite_prefix}::{}", test.name);
                if let Some(f) = filter
                    && !full_name.contains(f)
                {
                    continue;
                }
                cases.push((full_name, Vec::new()));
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
                    cases.push((full_name, vals));
                }
            }

            for (full_name, args) in cases {
                if !db_conns.contains_key(&test.db) {
                    let conn = rusqlite::Connection::open_in_memory()
                        .map_err(|e| format!("failed to open in-memory SQLite DB: {e}"))?;
                    conn.execute_batch("PRAGMA foreign_keys = ON;")
                        .map_err(|e| format!("failed to enable SQLite foreign_keys: {e}"))?;
                    conn.execute_batch(ddl_sql)
                        .map_err(|e| format!("failed to apply schema DDL: {e}"))?;
                    if let Some(db_id) = test.db {
                        apply_db_chain(&conn, plan, db_id, &interp)?;
                    }
                    db_conns.insert(test.db, conn);
                }
                let conn = &db_conns[&test.db];
                conn.execute_batch("SAVEPOINT rpcql_test;")
                    .map_err(|e| format!("failed to start savepoint: {e}"))?;
                let mut host = SqliteTestHost {
                    runner: SqliteRunner::new(conn),
                };
                let res = interp.eval_test(test, args, &mut host);
                let _ = conn.execute_batch("ROLLBACK TO rpcql_test; RELEASE rpcql_test;");
                match res {
                    Ok(()) => {
                        summary.passed += 1;
                        summary.outcomes.push(TestCaseOutcome {
                            full_name,
                            error: None,
                        });
                    }
                    Err(err) => {
                        summary.failed += 1;
                        summary.outcomes.push(TestCaseOutcome {
                            full_name,
                            error: Some(err.to_string()),
                        });
                    }
                }
            }
        }
    }
    Ok(summary)
}

/// Runs `EXPLAIN QUERY PLAN` for each lowered SQL statement and formats each plan as indented
/// lines matching the `sqlite3` CLI hierarchy.
///
/// When `db_path` is `Some`, opens the existing SQLite database file read-only (stripping an
/// optional `sqlite://` prefix). When `db_path` is `None`, opens an in-memory database and
/// initializes it with `ddl_sql`.
pub fn explain_query_plans(
    db_path: Option<&str>,
    ddl_sql: Option<&str>,
    statements: &[(&SqlQuery, &[ParamValue<SqliteScalar>])],
) -> Result<Vec<Vec<String>>, SqliteError> {
    let conn = match db_path {
        Some(raw) => {
            let trimmed = raw.strip_prefix("sqlite://").unwrap_or(raw);
            if trimmed == ":memory:" {
                let conn = rusqlite::Connection::open_in_memory()?;
                if let Some(ddl) = ddl_sql {
                    conn.execute_batch(ddl)?;
                }
                conn
            } else {
                rusqlite::Connection::open_with_flags(
                    trimmed,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?
            }
        }
        None => {
            let conn = rusqlite::Connection::open_in_memory()?;
            if let Some(ddl) = ddl_sql {
                conn.execute_batch(ddl)?;
            }
            conn
        }
    };

    let mut all_plans = Vec::with_capacity(statements.len());
    for &(query, params) in statements {
        let bound_vals = bind_params(params, &query.param_bindings)?;
        let explain_sql = format!("EXPLAIN QUERY PLAN {}", query.sql);
        let mut stmt = conn.prepare(&explain_sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(bound_vals.iter()))?;
        let mut raw_nodes: Vec<(i64, i64, String)> = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let parent: i64 = row.get(1)?;
            let detail: String = row.get(3)?;
            raw_nodes.push((id, parent, detail));
        }

        let mut depths: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
        let mut lines = Vec::with_capacity(raw_nodes.len());
        for (id, parent, detail) in raw_nodes {
            let depth = depths.get(&parent).map_or(0, |d| d + 1);
            depths.insert(id, depth);
            let indent = "   ".repeat(depth);
            lines.push(format!("{indent}|--{detail}"));
        }
        all_plans.push(lines);
    }
    Ok(all_plans)
}

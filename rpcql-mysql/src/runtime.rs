use crate::dialect::{MariadbDialect, MysqlDialect};
use rpcql_core::{
    BinOp, CompiledModule, Dialect, DialectError, EnumVariantKind, FORMAT_VERSION, HostRuntime,
    Literal, ParamBinding, ParamShape, ParamValue, RowCardinality, SchemaMismatchError, SqlQuery,
    Type, UnOp,
};
use rpcql_interp::{
    Budgets, EnumPayload, EnumTemplatePayload, Interpreter, ResultTemplate, RuntimeError, Value,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

/// Scalar value representation for MySQL / MariaDB.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MysqlScalar {
    Bool(bool),
    Int(i64),
    Float8(f64),
    Numeric(String),
    Text(String),
    Blob(Vec<u8>),
    Datetime(String),
    Timestamp(String),
    Date(String),
    Time(String),
    Json(String),
}

/// Error returned when planning a MySQL query or modification.
#[derive(Debug)]
pub enum MysqlError {
    Module(String),
    Args(String),
    Runtime(RuntimeError),
    Dialect(DialectError),
    Schema(SchemaMismatchError),
}

impl fmt::Display for MysqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Module(msg) | Self::Args(msg) => f.write_str(msg),
            Self::Runtime(err) => write!(f, "{err}"),
            Self::Dialect(err) => write!(f, "{err}"),
            Self::Schema(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for MysqlError {}

impl From<RuntimeError> for MysqlError {
    fn from(err: RuntimeError) -> Self {
        Self::Runtime(err)
    }
}

impl From<DialectError> for MysqlError {
    fn from(err: DialectError) -> Self {
        Self::Dialect(err)
    }
}

impl From<SchemaMismatchError> for MysqlError {
    fn from(err: SchemaMismatchError) -> Self {
        Self::Schema(err)
    }
}

/// A planned SQL statement and positional bound parameters ready for any MySQL driver.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedSql {
    pub sql: String,
    pub params: Vec<Option<MysqlScalar>>,
}

/// Tagged JSON wire representation of one bound parameter emitted by the plan-only C ABI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MysqlParamJson {
    Null,
    Bool { value: bool },
    Int { value: i64 },
    Float8 { value: f64 },
    Numeric { value: String },
    Text { value: String },
    /// Standard base64-encoded bytes.
    Blob { value: String },
    Datetime { value: String },
    Timestamp { value: String },
    Date { value: String },
    Time { value: String },
    Json { value: String },
}

/// Sentinel key used inside [`PlannedQueryValue::template`] to mark an embedded query slot.
/// `$` is not a valid rpcql identifier character, so it never collides with user struct fields.
pub const REL_SLOT_KEY: &str = "$rpcql_rel";

/// Internal wrapper key used to escape user `json` scalar objects that happen to collide with
/// [`REL_SLOT_KEY`] or this key itself inside [`PlannedQueryValue::template`].
const REL_LITERAL_KEY: &str = "$rpcql_lit";

/// One planned SQL query and its expected row cardinality inside a [`PlannedQueryValue`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedQuerySlot {
    pub sql: PlannedSql,
    pub cardinality: RowCardinality,
}

/// Planned execution for a composite or single-row `query` entry point: execute `queries[0..n]`
/// in order against the host MySQL connection, then splice the resulting row arrays into
/// `template` (where each slot appears as `{"$rpcql_rel": i}`).
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedQueryValue {
    pub queries: Vec<PlannedQuerySlot>,
    pub template: serde_json::Value,
}

/// JSON wire representation of [`PlannedQuerySlot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedQuerySlotJson {
    pub sql: PlannedSqlJson,
    pub cardinality: RowCardinality,
}

/// JSON wire representation of [`PlannedQueryValue`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedQueryValueJson {
    pub queries: Vec<PlannedQuerySlotJson>,
    pub template: serde_json::Value,
}

impl PlannedQueryValue {
    pub fn to_json_wire(&self) -> Result<PlannedQueryValueJson, String> {
        let mut queries = Vec::with_capacity(self.queries.len());
        for slot in &self.queries {
            queries.push(PlannedQuerySlotJson {
                sql: slot.sql.to_json_wire()?,
                cardinality: slot.cardinality,
            });
        }
        Ok(PlannedQueryValueJson {
            queries,
            template: self.template.clone(),
        })
    }

    /// Splices the raw row arrays returned by executing `self.queries` in order into
    /// `self.template`, enforcing `Optional` (`First<R>`) and `One` (`One<R>`) cardinality.
    pub fn materialize(
        &self,
        query_name: &str,
        row_results: Vec<Vec<serde_json::Value>>,
    ) -> Result<serde_json::Value, MysqlError> {
        if row_results.len() != self.queries.len() {
            return Err(MysqlError::Module(format!(
                "query `{query_name}`: expected {} query result(s), got {}",
                self.queries.len(),
                row_results.len()
            )));
        }
        let mut slots = Vec::with_capacity(self.queries.len());
        for (slot, rows) in self.queries.iter().zip(row_results.into_iter()) {
            let val = match slot.cardinality {
                RowCardinality::Many => serde_json::Value::Array(rows),
                RowCardinality::Optional => {
                    rows.into_iter().next().unwrap_or(serde_json::Value::Null)
                }
                RowCardinality::One => match rows.len() {
                    0 => {
                        return Err(MysqlError::Module(format!(
                            "query `{query_name}`: `one()` expected exactly 1 row, got 0"
                        )));
                    }
                    1 => rows.into_iter().next().unwrap(),
                    _ => {
                        return Err(MysqlError::Module(format!(
                            "query `{query_name}`: `one()` expected exactly 1 row, got more than 1"
                        )));
                    }
                },
            };
            slots.push(val);
        }
        Ok(splice_template(&self.template, &slots))
    }
}

fn splice_template(tpl: &serde_json::Value, slots: &[serde_json::Value]) -> serde_json::Value {
    match tpl {
        serde_json::Value::Object(map) => {
            if map.len() == 1 {
                if let Some(lit) = map.get(REL_LITERAL_KEY) {
                    return lit.clone();
                }
                if let Some(idx) = map.get(REL_SLOT_KEY).and_then(|v| v.as_u64())
                    && let Some(val) = slots.get(idx as usize)
                {
                    return val.clone();
                }
            }
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), splice_template(v, slots));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|it| splice_template(it, slots)).collect())
        }
        other => other.clone(),
    }
}

/// JSON wire representation of [`PlannedSql`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedSqlJson {
    pub sql: String,
    pub params: Vec<MysqlParamJson>,
}

impl PlannedSql {
    pub fn to_json_wire(&self) -> Result<PlannedSqlJson, String> {
        let mut params = Vec::with_capacity(self.params.len());
        for param in &self.params {
            let wire = match param {
                None => MysqlParamJson::Null,
                Some(MysqlScalar::Bool(b)) => MysqlParamJson::Bool { value: *b },
                Some(MysqlScalar::Int(i)) => MysqlParamJson::Int { value: *i },
                Some(MysqlScalar::Float8(f)) => {
                    if !f.is_finite() {
                        return Err(format!("cannot encode non-finite float `{f}` as JSON"));
                    }
                    MysqlParamJson::Float8 { value: *f }
                }
                Some(MysqlScalar::Numeric(s)) => MysqlParamJson::Numeric { value: s.clone() },
                Some(MysqlScalar::Text(s)) => MysqlParamJson::Text { value: s.clone() },
                Some(MysqlScalar::Blob(b)) => MysqlParamJson::Blob {
                    value: encode_base64(b),
                },
                Some(MysqlScalar::Datetime(s)) => MysqlParamJson::Datetime { value: s.clone() },
                Some(MysqlScalar::Timestamp(s)) => MysqlParamJson::Timestamp { value: s.clone() },
                Some(MysqlScalar::Date(s)) => MysqlParamJson::Date { value: s.clone() },
                Some(MysqlScalar::Time(s)) => MysqlParamJson::Time { value: s.clone() },
                Some(MysqlScalar::Json(s)) => MysqlParamJson::Json { value: s.clone() },
            };
            params.push(wire);
        }
        Ok(PlannedSqlJson {
            sql: self.sql.clone(),
            params,
        })
    }
}

/// `HostRuntime` implementation for MySQL scalar types.
#[derive(Debug, Default, Clone, Copy)]
pub struct MysqlRuntime;

impl HostRuntime for MysqlRuntime {
    type Scalar = MysqlScalar;

    fn from_literal(&self, lit: &Literal) -> Result<Self::Scalar, String> {
        match lit {
            Literal::Bool(b) => Ok(MysqlScalar::Bool(*b)),
            Literal::Int(i) => Ok(MysqlScalar::Int(*i)),
            Literal::Float(f) => Ok(MysqlScalar::Float8(*f)),
            Literal::String(s) => Ok(MysqlScalar::Text(s.clone())),
            Literal::Unknown | Literal::Unit => Err("not a scalar literal".to_string()),
        }
    }

    fn as_bool(&self, val: &Self::Scalar) -> Option<bool> {
        match val {
            MysqlScalar::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_int(&self, val: &Self::Scalar) -> Option<i64> {
        match val {
            MysqlScalar::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn eval_unop(&self, op: UnOp, val: &Self::Scalar) -> Result<Self::Scalar, String> {
        match (op, val) {
            (UnOp::Neg, MysqlScalar::Int(i)) => i
                .checked_neg()
                .map(MysqlScalar::Int)
                .ok_or_else(|| "integer overflow".to_string()),
            (UnOp::Neg, MysqlScalar::Float8(f)) => Ok(MysqlScalar::Float8(-f)),
            (UnOp::Neg, MysqlScalar::Numeric(s)) => {
                let mut d = parse_decimal(s)?;
                d.neg = !d.neg && d.coeff != 0;
                Ok(MysqlScalar::Numeric(d.format()))
            }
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
            (MysqlScalar::Int(a), MysqlScalar::Int(b)) => {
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
                Ok(MysqlScalar::Int(r))
            }
            (MysqlScalar::Float8(a), MysqlScalar::Float8(b)) => {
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
                    _ => return Err(format!("unsupported float8 op {op}")),
                };
                Ok(MysqlScalar::Float8(r))
            }
            (MysqlScalar::Numeric(a), MysqlScalar::Numeric(b)) => {
                eval_numeric_binop(op, a, b).map(MysqlScalar::Numeric)
            }
            _ => Err(format!(
                "unsupported script-phase binop {op} on {left:?} and {right:?}"
            )),
        }
    }

    fn cmp_scalar(&self, left: &Self::Scalar, right: &Self::Scalar) -> Result<Ordering, String> {
        match (left, right) {
            (MysqlScalar::Bool(a), MysqlScalar::Bool(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Int(a), MysqlScalar::Int(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Float8(a), MysqlScalar::Float8(b)) => a
                .partial_cmp(b)
                .ok_or_else(|| "cannot compare NaN".to_string()),
            (MysqlScalar::Numeric(a), MysqlScalar::Numeric(b)) => {
                Ok(parse_decimal(a)?.cmp_numeric(&parse_decimal(b)?))
            }
            (MysqlScalar::Text(a), MysqlScalar::Text(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Blob(a), MysqlScalar::Blob(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Datetime(a), MysqlScalar::Datetime(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Timestamp(a), MysqlScalar::Timestamp(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Date(a), MysqlScalar::Date(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Time(a), MysqlScalar::Time(b)) => Ok(a.cmp(b)),
            _ => Err(format!("cannot compare {left:?} and {right:?}")),
        }
    }

    fn eval_cast(
        &self,
        val: &Self::Scalar,
        to: &rpcql_core::ScalarType,
    ) -> Result<Self::Scalar, String> {
        match (val, to.as_str()) {
            (MysqlScalar::Bool(b), "bool") => Ok(MysqlScalar::Bool(*b)),
            (MysqlScalar::Int(i), "int") => Ok(MysqlScalar::Int(*i)),
            (MysqlScalar::Float8(f), "float8") => Ok(MysqlScalar::Float8(*f)),
            (MysqlScalar::Numeric(s), "numeric") => Ok(MysqlScalar::Numeric(s.clone())),
            (MysqlScalar::Text(s), "text") => Ok(MysqlScalar::Text(s.clone())),
            (MysqlScalar::Blob(b), "blob") => Ok(MysqlScalar::Blob(b.clone())),
            (MysqlScalar::Datetime(s), "datetime") => Ok(MysqlScalar::Datetime(s.clone())),
            (MysqlScalar::Timestamp(s), "timestamp") => Ok(MysqlScalar::Timestamp(s.clone())),
            (MysqlScalar::Date(s), "date") => Ok(MysqlScalar::Date(s.clone())),
            (MysqlScalar::Time(s), "time") => Ok(MysqlScalar::Time(s.clone())),
            (MysqlScalar::Json(s), "json") => Ok(MysqlScalar::Json(s.clone())),
            (MysqlScalar::Text(s), "numeric") => Ok(MysqlScalar::Numeric(s.clone())),
            (MysqlScalar::Text(s), "datetime") => Ok(MysqlScalar::Datetime(s.clone())),
            (MysqlScalar::Text(s), "timestamp") => Ok(MysqlScalar::Timestamp(s.clone())),
            (MysqlScalar::Text(s), "date") => Ok(MysqlScalar::Date(s.clone())),
            (MysqlScalar::Text(s), "time") => Ok(MysqlScalar::Time(s.clone())),
            (MysqlScalar::Text(s), "json") => Ok(MysqlScalar::Json(s.clone())),
            (MysqlScalar::Bool(b), "float8") => {
                Ok(MysqlScalar::Float8(if *b { 1.0 } else { 0.0 }))
            }
            (MysqlScalar::Bool(b), "numeric") => {
                Ok(MysqlScalar::Numeric(if *b { "1" } else { "0" }.to_string()))
            }
            (MysqlScalar::Int(i), "numeric") => Ok(MysqlScalar::Numeric(i.to_string())),
            (MysqlScalar::Float8(f), "numeric") => Ok(MysqlScalar::Numeric(f.to_string())),
            (MysqlScalar::Int(i), "float8") => Ok(MysqlScalar::Float8(*i as f64)),
            (MysqlScalar::Numeric(s), "float8") | (MysqlScalar::Text(s), "float8") => s
                .trim()
                .parse::<f64>()
                .map(MysqlScalar::Float8)
                .map_err(|e| format!("cannot cast `{s}` to `float8`: {e}")),
            (MysqlScalar::Bool(b), "int") => Ok(MysqlScalar::Int(i64::from(*b))),
            (MysqlScalar::Float8(f), "int") => {
                if !f.is_finite() {
                    return Err(format!("cannot cast non-finite float `{f}` to `int`"));
                }
                let rounded = f.round();
                // `i64::MIN as f64` is exact (-2^63); its negation is 2^63, one past `i64::MAX`.
                if rounded < i64::MIN as f64 || rounded >= -(i64::MIN as f64) {
                    return Err(format!("float `{f}` out of range for `int`"));
                }
                Ok(MysqlScalar::Int(rounded as i64))
            }
            (MysqlScalar::Numeric(s), "int") => {
                parse_decimal(s)?.to_i64_rounded().map(MysqlScalar::Int)
            }
            (MysqlScalar::Text(s), "int") => s
                .trim()
                .parse::<i64>()
                .map(MysqlScalar::Int)
                .map_err(|e| format!("cannot cast `{s}` to `int`: {e}")),
            (MysqlScalar::Int(i), "bool") => Ok(MysqlScalar::Bool(*i != 0)),
            (MysqlScalar::Float8(f), "bool") => {
                if !f.is_finite() {
                    return Err(format!("cannot cast non-finite float `{f}` to `bool`"));
                }
                Ok(MysqlScalar::Bool(*f != 0.0))
            }
            (MysqlScalar::Numeric(s), "bool") => Ok(MysqlScalar::Bool(!parse_decimal(s)?.is_zero())),
            (MysqlScalar::Text(s), "bool") => match s.trim() {
                "true" | "1" => Ok(MysqlScalar::Bool(true)),
                "false" | "0" => Ok(MysqlScalar::Bool(false)),
                _ => Err(format!("cannot cast `{s}` to `bool`")),
            },
            (MysqlScalar::Bool(b), "json") => {
                Ok(MysqlScalar::Json(if *b { "true" } else { "false" }.to_string()))
            }
            (MysqlScalar::Int(i), "json") => Ok(MysqlScalar::Json(i.to_string())),
            (MysqlScalar::Float8(f), "json") => {
                if !f.is_finite() {
                    return Err(format!("cannot cast non-finite float `{f}` to `json`"));
                }
                Ok(MysqlScalar::Json(f.to_string()))
            }
            (MysqlScalar::Numeric(s), "json") => Ok(MysqlScalar::Json(parse_decimal(s)?.format())),
            (MysqlScalar::Json(s), target @ ("int" | "float8" | "numeric")) => {
                let jv: serde_json::Value = serde_json::from_str(s)
                    .map_err(|e| format!("cannot cast invalid json `{s}` to `{target}`: {e}"))?;
                match jv {
                    serde_json::Value::Number(n) => {
                        self.eval_cast(&MysqlScalar::Numeric(n.to_string()), to)
                    }
                    serde_json::Value::Bool(b) => self.eval_cast(&MysqlScalar::Bool(b), to),
                    serde_json::Value::String(inner) => {
                        if target == "numeric" {
                            let _ = parse_decimal(&inner)?;
                        }
                        self.eval_cast(&MysqlScalar::Text(inner), to)
                    }
                    _ => Err(format!("cannot cast json `{s}` to `{target}`")),
                }
            }
            (MysqlScalar::Bool(b), "blob") => {
                Ok(MysqlScalar::Blob(if *b { b"1" } else { b"0" }.to_vec()))
            }
            (MysqlScalar::Int(i), "blob") => Ok(MysqlScalar::Blob(i.to_string().into_bytes())),
            (MysqlScalar::Float8(f), "blob") => Ok(MysqlScalar::Blob(f.to_string().into_bytes())),
            (MysqlScalar::Numeric(s), "blob") => Ok(MysqlScalar::Blob(s.as_bytes().to_vec())),
            (MysqlScalar::Text(s), "blob") => Ok(MysqlScalar::Blob(s.as_bytes().to_vec())),
            (MysqlScalar::Blob(b), "bool" | "int" | "float8" | "numeric") => {
                let s = std::str::from_utf8(b)
                    .map_err(|e| format!("cannot cast blob to `{to}`: {e}"))?;
                if to.as_str() == "numeric" {
                    let _ = parse_decimal(s)?;
                }
                self.eval_cast(&MysqlScalar::Text(s.to_string()), to)
            }
            (MysqlScalar::Datetime(s), "timestamp") => Ok(MysqlScalar::Timestamp(s.clone())),
            (MysqlScalar::Timestamp(s), "datetime") => Ok(MysqlScalar::Datetime(s.clone())),
            (MysqlScalar::Datetime(s) | MysqlScalar::Timestamp(s), "date") => {
                let date_part = s.trim().split([' ', 'T', 't']).next().unwrap_or("");
                if date_part.is_empty() {
                    return Err(format!("cannot cast `{s}` to `date`"));
                }
                Ok(MysqlScalar::Date(date_part.to_string()))
            }
            (MysqlScalar::Datetime(s) | MysqlScalar::Timestamp(s), "time") => {
                let time_part = s.trim().split([' ', 'T', 't']).nth(1).unwrap_or("00:00:00");
                Ok(MysqlScalar::Time(time_part.to_string()))
            }
            (MysqlScalar::Date(s), "datetime") => {
                Ok(MysqlScalar::Datetime(format!("{} 00:00:00", s.trim())))
            }
            (MysqlScalar::Date(s), "timestamp") => {
                Ok(MysqlScalar::Timestamp(format!("{} 00:00:00", s.trim())))
            }
            (MysqlScalar::Date(_), "time") => Ok(MysqlScalar::Time("00:00:00".to_string())),
            (MysqlScalar::Time(_), "date") => Ok(MysqlScalar::Date("0000-00-00".to_string())),
            (MysqlScalar::Time(s), "datetime") => {
                Ok(MysqlScalar::Datetime(format!("0000-00-00 {}", s.trim())))
            }
            (MysqlScalar::Time(s), "timestamp") => {
                Ok(MysqlScalar::Timestamp(format!("0000-00-00 {}", s.trim())))
            }
            (
                MysqlScalar::Date(s)
                | MysqlScalar::Datetime(s)
                | MysqlScalar::Timestamp(s)
                | MysqlScalar::Time(s),
                "int" | "float8" | "numeric",
            ) => {
                let kind = match val {
                    MysqlScalar::Date(_) => "date",
                    MysqlScalar::Datetime(_) => "datetime",
                    MysqlScalar::Timestamp(_) => "timestamp",
                    MysqlScalar::Time(_) => "time",
                    _ => unreachable!(),
                };
                let num_str = temporal_to_numeric_str(kind, s)?;
                self.eval_cast(&MysqlScalar::Numeric(num_str), to)
            }
            (MysqlScalar::Bool(b), "text") => {
                Ok(MysqlScalar::Text(if *b { "1" } else { "0" }.to_string()))
            }
            (MysqlScalar::Int(i), "text") => Ok(MysqlScalar::Text(i.to_string())),
            (MysqlScalar::Float8(f), "text") => Ok(MysqlScalar::Text(f.to_string())),
            (
                MysqlScalar::Numeric(s)
                | MysqlScalar::Datetime(s)
                | MysqlScalar::Timestamp(s)
                | MysqlScalar::Date(s)
                | MysqlScalar::Time(s)
                | MysqlScalar::Json(s),
                "text",
            ) => Ok(MysqlScalar::Text(s.clone())),
            (MysqlScalar::Blob(b), "text") => String::from_utf8(b.clone())
                .map(MysqlScalar::Text)
                .map_err(|e| format!("cannot cast blob to `text`: {e}")),
            _ => Err(format!("cannot cast {val:?} to `{to}`")),
        }
    }
}

/// Pure, connection-free planner that executes the script phase of a compiled MySQL `rpcql`
/// module and lowers the resulting relation or modification plan into `(sql, params)`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MysqlPlanner {
    budgets: Budgets,
}

impl MysqlPlanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_budgets(mut self, budgets: Budgets) -> Self {
        self.budgets = budgets;
        self
    }

    pub fn plan_query(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<MysqlScalar>>,
    ) -> Result<PlannedSql, MysqlError> {
        check_module_header(module)?;
        let interp = Interpreter::new(module, &MysqlRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_query(query, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let SqlQuery {
            sql,
            param_bindings,
        } = dialect_for(module).lower_to_sql(&eval_out.graph, &shapes)?;
        let params = flatten_bindings(&eval_out.params, &param_bindings)?;
        Ok(PlannedSql { sql, params })
    }

    pub fn plan_query_json(
        &self,
        module: &CompiledModule,
        query: &str,
        args_json: &serde_json::Value,
    ) -> Result<PlannedSql, MysqlError> {
        check_module_header(module)?;
        let q = module
            .queries
            .iter()
            .find(|item| item.name == query)
            .ok_or_else(|| MysqlError::Module(format!("unknown query `{query}`")))?;
        let args = decode_args_json(module, "query", &q.name, &q.named_params, args_json)
            .map_err(MysqlError::Args)?;
        self.plan_query(module, query, args)
    }

    /// Plans any `query` entry point (including `First<R>`, `One<R>`, scalars, `Maybe`, structs,
    /// enums, tuples, and lists) into an ordered list of SQL queries plus a JSON result template.
    pub fn plan_query_value(
        &self,
        module: &CompiledModule,
        query: &str,
        args: Vec<Value<MysqlScalar>>,
    ) -> Result<PlannedQueryValue, MysqlError> {
        check_module_header(module)?;
        let interp = Interpreter::new(module, &MysqlRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_query_value(query, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let mut queries = Vec::with_capacity(eval_out.queries.len());
        for slot in &eval_out.queries {
            let SqlQuery {
                sql,
                param_bindings,
            } = dialect_for(module).lower_to_sql(&slot.graph, &shapes)?;
            let params = flatten_bindings(&eval_out.params, &param_bindings)?;
            queries.push(PlannedQuerySlot {
                sql: PlannedSql { sql, params },
                cardinality: slot.cardinality,
            });
        }
        let template = render_mysql_template(&eval_out.template)
            .map_err(|msg| MysqlError::Dialect(DialectError(msg)))?;
        Ok(PlannedQueryValue { queries, template })
    }

    pub fn plan_query_value_json(
        &self,
        module: &CompiledModule,
        query: &str,
        args_json: &serde_json::Value,
    ) -> Result<PlannedQueryValue, MysqlError> {
        check_module_header(module)?;
        let q = module
            .queries
            .iter()
            .find(|item| item.name == query)
            .ok_or_else(|| MysqlError::Module(format!("unknown query `{query}`")))?;
        let args = decode_args_json(module, "query", &q.name, &q.named_params, args_json)
            .map_err(MysqlError::Args)?;
        self.plan_query_value(module, query, args)
    }

    pub fn plan_mod(
        &self,
        module: &CompiledModule,
        modify: &str,
        args: Vec<Value<MysqlScalar>>,
    ) -> Result<Option<PlannedSql>, MysqlError> {
        check_module_header(module)?;
        let interp = Interpreter::new(module, &MysqlRuntime).with_budgets(self.budgets);
        let eval_out = interp.eval_modify(modify, args)?;
        let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
        let Some(SqlQuery {
            sql,
            param_bindings,
        }) = dialect_for(module).lower_mod_to_sql(&eval_out.plan, &shapes)?
        else {
            return Ok(None);
        };
        let params = flatten_bindings(&eval_out.params, &param_bindings)?;
        Ok(Some(PlannedSql { sql, params }))
    }

    pub fn plan_mod_json(
        &self,
        module: &CompiledModule,
        modify: &str,
        args_json: &serde_json::Value,
    ) -> Result<Option<PlannedSql>, MysqlError> {
        check_module_header(module)?;
        let m = module
            .modifications
            .iter()
            .find(|item| item.name == modify)
            .ok_or_else(|| MysqlError::Module(format!("unknown modify `{modify}`")))?;
        let args = decode_args_json(module, "modify", &m.name, &m.named_params, args_json)
            .map_err(MysqlError::Args)?;
        self.plan_mod(module, modify, args)
    }
}

fn dialect_for(module: &CompiledModule) -> &'static dyn Dialect {
    if module.dialect == "mariadb" {
        &MariadbDialect
    } else {
        &MysqlDialect
    }
}

pub(crate) fn check_module_header(module: &CompiledModule) -> Result<(), MysqlError> {
    if module.format_version != FORMAT_VERSION {
        return Err(MysqlError::Module(format!(
            "module format_version {} does not match runtime {FORMAT_VERSION}",
            module.format_version
        )));
    }
    if !matches!(module.dialect.as_str(), "mysql" | "mariadb") {
        return Err(MysqlError::Module(format!(
            "module targets dialect `{}`, expected `mysql` or `mariadb`",
            module.dialect
        )));
    }
    Ok(())
}

fn flatten_bindings(
    eval_params: &[ParamValue<MysqlScalar>],
    bindings: &[ParamBinding],
) -> Result<Vec<Option<MysqlScalar>>, MysqlError> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let val = match binding {
            ParamBinding::Whole(idx) => match &eval_params[*idx] {
                ParamValue::Scalar(s) => Some(s.clone()),
                ParamValue::Unknown => None,
                ParamValue::List(_) => {
                    return Err(MysqlError::Dialect(DialectError(
                        "unexpected whole list param in MySQL".to_string(),
                    )));
                }
            },
            ParamBinding::ListElem { param, index } => match &eval_params[*param] {
                ParamValue::List(items) => items[*index].clone(),
                _ => {
                    return Err(MysqlError::Dialect(DialectError(
                        "expected list param for ListElem binding".to_string(),
                    )));
                }
            },
        };
        out.push(val);
    }
    Ok(out)
}

pub fn decode_args_json(
    module: &CompiledModule,
    kind: &str,
    name: &str,
    named_params: &[(String, Type)],
    json: &serde_json::Value,
) -> Result<Vec<Value<MysqlScalar>>, String> {
    let arr = json
        .as_array()
        .ok_or_else(|| "expected JSON array of positional arguments".to_string())?;
    if arr.len() != named_params.len() {
        return Err(format!(
            "{kind} `{name}` expects {} argument(s), found {}",
            named_params.len(),
            arr.len()
        ));
    }
    named_params
        .iter()
        .zip(arr.iter())
        .map(|((_, ty), jv)| decode_value_json(module, ty, jv))
        .collect()
}

pub fn decode_value_json(
    module: &CompiledModule,
    ty: &Type,
    jv: &serde_json::Value,
) -> Result<Value<MysqlScalar>, String> {
    if jv.is_null() {
        return match ty {
            Type::Maybe(_) => Ok(Value::Unknown),
            Type::Unit => Ok(Value::Unit),
            Type::List(_) => Ok(Value::List(Vec::new())),
            other => Err(format!("unexpected null for non-nullable type `{other}`")),
        };
    }
    match ty {
        Type::Maybe(inner) => decode_value_json(module, inner, jv),
        Type::Unit => Ok(Value::Unit),
        Type::Scalar(s) => {
            let scalar = match s.as_str() {
                "bool" => MysqlScalar::Bool(
                    jv.as_bool()
                        .ok_or_else(|| format!("expected bool, got {jv}"))?,
                ),
                "int" => MysqlScalar::Int(
                    jv.as_i64()
                        .ok_or_else(|| format!("expected int, got {jv}"))?,
                ),
                "float8" => MysqlScalar::Float8(
                    jv.as_f64()
                        .ok_or_else(|| format!("expected float8, got {jv}"))?,
                ),
                "numeric" => {
                    if let Some(raw) = jv.as_str() {
                        MysqlScalar::Numeric(raw.to_string())
                    } else if jv.is_number() {
                        MysqlScalar::Numeric(jv.to_string())
                    } else {
                        return Err(format!("expected numeric string or number, got {jv}"));
                    }
                }
                "text" => MysqlScalar::Text(
                    jv.as_str()
                        .ok_or_else(|| format!("expected text string, got {jv}"))?
                        .to_string(),
                ),
                "blob" => {
                    if let Some(arr) = jv.as_array() {
                        let bytes = arr
                            .iter()
                            .map(|b| {
                                b.as_u64()
                                    .and_then(|n| u8::try_from(n).ok())
                                    .ok_or_else(|| "invalid byte in blob array".to_string())
                            })
                            .collect::<Result<Vec<u8>, _>>()?;
                        MysqlScalar::Blob(bytes)
                    } else if let Some(raw) = jv.as_str() {
                        if let Some(hex) = raw.strip_prefix("\\x").or_else(|| raw.strip_prefix("\\X")) {
                            MysqlScalar::Blob(decode_hex(hex)?)
                        } else {
                            MysqlScalar::Blob(decode_base64(raw)?)
                        }
                    } else {
                        return Err(format!(
                            "expected base64, \\x hex string, or byte array for blob, got {jv}"
                        ));
                    }
                }
                "datetime" => MysqlScalar::Datetime(
                    jv.as_str()
                        .ok_or_else(|| format!("expected datetime string, got {jv}"))?
                        .to_string(),
                ),
                "timestamp" => MysqlScalar::Timestamp(
                    jv.as_str()
                        .ok_or_else(|| format!("expected timestamp string, got {jv}"))?
                        .to_string(),
                ),
                "date" => MysqlScalar::Date(
                    jv.as_str()
                        .ok_or_else(|| format!("expected date string, got {jv}"))?
                        .to_string(),
                ),
                "time" => MysqlScalar::Time(
                    jv.as_str()
                        .ok_or_else(|| format!("expected time string, got {jv}"))?
                        .to_string(),
                ),
                "json" => MysqlScalar::Json(
                    jv.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| jv.to_string()),
                ),
                other => return Err(format!("unsupported MySQL scalar type `{other}`")),
            };
            Ok(Value::Scalar(scalar))
        }
        Type::List(inner) => {
            let arr = jv
                .as_array()
                .ok_or_else(|| format!("expected JSON array for `{ty}`"))?;
            let items = arr
                .iter()
                .map(|it| decode_value_json(module, inner, it))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::List(items))
        }
        Type::Tuple(ts) => {
            let arr = jv
                .as_array()
                .ok_or_else(|| format!("expected JSON array for tuple `{ty}`"))?;
            if arr.len() != ts.len() {
                return Err(format!(
                    "expected {}-element array for `{ty}`, found {}",
                    ts.len(),
                    arr.len()
                ));
            }
            let items = ts
                .iter()
                .zip(arr.iter())
                .map(|(t, it)| decode_value_json(module, t, it))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Tuple(items))
        }
        Type::Struct { id, name, args } => {
            let obj = jv
                .as_object()
                .ok_or_else(|| format!("expected JSON object for struct `{name}`"))?;
            let def = module
                .structs
                .iter()
                .find(|s| s.id == *id)
                .ok_or_else(|| format!("missing struct definition `{name}`"))?;
            let mut fields = BTreeMap::new();
            for f in &def.fields {
                let fty = f.ty.substitute(args);
                let val = match obj.get(&f.name) {
                    Some(fv) => decode_value_json(module, &fty, fv)?,
                    None if fty.is_maybe() => Value::Unknown,
                    None => {
                        return Err(format!(
                            "missing required field `{}` in struct `{name}`",
                            f.name
                        ));
                    }
                };
                fields.insert(f.name.clone(), val);
            }
            Ok(Value::Struct {
                struct_id: *id,
                fields,
            })
        }
        Type::Enum { id, name, args } => {
            let def = module
                .enums
                .iter()
                .find(|e| e.id == *id)
                .ok_or_else(|| format!("missing enum definition `{name}`"))?;
            if let Some(vname) = jv.as_str() {
                let var = def
                    .variants
                    .iter()
                    .find(|v| v.name == vname)
                    .ok_or_else(|| format!("unknown variant `{vname}` on enum `{name}`"))?;
                if !matches!(var.kind, EnumVariantKind::Unit) {
                    return Err(format!("variant `{name}::{vname}` requires a payload"));
                }
                return Ok(Value::Enum {
                    enum_id: *id,
                    variant: vname.to_string(),
                    payload: EnumPayload::Unit,
                });
            }
            let obj = jv
                .as_object()
                .filter(|o| o.len() == 1)
                .ok_or_else(|| format!("expected tagged JSON object or string for enum `{name}`"))?;
            let (vname, payload_jv) = obj.iter().next().unwrap();
            let var = def
                .variants
                .iter()
                .find(|v| v.name == *vname)
                .ok_or_else(|| format!("unknown variant `{vname}` on enum `{name}`"))?;
            let payload = match &var.kind {
                EnumVariantKind::Unit => {
                    if !payload_jv.is_null() {
                        return Err(format!(
                            "unit variant `{name}::{vname}` does not take a payload"
                        ));
                    }
                    EnumPayload::Unit
                }
                EnumVariantKind::Tuple(ts) if ts.len() == 1 => {
                    let t = ts[0].substitute(args);
                    EnumPayload::Tuple(vec![decode_value_json(module, &t, payload_jv)?])
                }
                EnumVariantKind::Tuple(ts) => {
                    let arr = payload_jv.as_array().ok_or_else(|| {
                        format!("expected JSON array for `{name}::{vname}` tuple payload")
                    })?;
                    if arr.len() != ts.len() {
                        return Err(format!(
                            "variant `{name}::{vname}` expects {} payload item(s), found {}",
                            ts.len(),
                            arr.len()
                        ));
                    }
                    let items = ts
                        .iter()
                        .zip(arr.iter())
                        .map(|(t, it)| decode_value_json(module, &t.substitute(args), it))
                        .collect::<Result<Vec<_>, _>>()?;
                    EnumPayload::Tuple(items)
                }
                EnumVariantKind::Struct(fs) => {
                    let fobj = payload_jv.as_object().ok_or_else(|| {
                        format!("expected JSON object for `{name}::{vname}` struct payload")
                    })?;
                    let mut map = BTreeMap::new();
                    for f in fs {
                        let fty = f.ty.substitute(args);
                        let val = match fobj.get(&f.name) {
                            Some(fv) => decode_value_json(module, &fty, fv)?,
                            None if fty.is_maybe() => Value::Unknown,
                            None => {
                                return Err(format!(
                                    "missing required field `{}` in `{name}::{vname}`",
                                    f.name
                                ));
                            }
                        };
                        map.insert(f.name.clone(), val);
                    }
                    EnumPayload::Struct(map)
                }
            };
            Ok(Value::Enum {
                enum_id: *id,
                variant: vname.clone(),
                payload,
            })
        }
        other => Err(format!("unsupported RPC argument type `{other}`")),
    }
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd-length hex string".to_string());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let num_chunks = clean.len() / 4;
    for (chunk_idx, chunk) in clean.chunks_exact(4).enumerate() {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if i < 2 || chunk_idx + 1 != num_chunks {
                    return Err("invalid base64 padding".to_string());
                }
                pad += 1;
            } else {
                if pad > 0 {
                    return Err("invalid base64 padding".to_string());
                }
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err(format!("invalid base64 character `{}`", b as char)),
                };
            }
        }
        let triple = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

fn escape_template_json(val: serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            if map.len() == 1
                && (map.contains_key(REL_SLOT_KEY) || map.contains_key(REL_LITERAL_KEY))
            {
                let mut wrapped = serde_json::Map::with_capacity(1);
                wrapped.insert(
                    REL_LITERAL_KEY.to_string(),
                    serde_json::Value::Object(map),
                );
                serde_json::Value::Object(wrapped)
            } else {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k, escape_template_json(v));
                }
                serde_json::Value::Object(out)
            }
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(escape_template_json).collect())
        }
        other => other,
    }
}

fn mysql_scalar_to_json(scalar: &MysqlScalar) -> Result<serde_json::Value, String> {
    Ok(match scalar {
        MysqlScalar::Bool(b) => serde_json::Value::Bool(*b),
        MysqlScalar::Int(i) => serde_json::Value::Number((*i).into()),
        MysqlScalar::Float8(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| format!("cannot encode non-finite float `{f}` as JSON"))?,
        MysqlScalar::Blob(bytes) => serde_json::Value::String(encode_base64(bytes)),
        MysqlScalar::Json(s) => match serde_json::from_str::<serde_json::Value>(s) {
            Ok(parsed) => escape_template_json(parsed),
            Err(_) => serde_json::Value::String(s.clone()),
        },
        MysqlScalar::Numeric(s)
        | MysqlScalar::Text(s)
        | MysqlScalar::Datetime(s)
        | MysqlScalar::Timestamp(s)
        | MysqlScalar::Date(s)
        | MysqlScalar::Time(s) => serde_json::Value::String(s.clone()),
    })
}

fn render_mysql_template(
    tpl: &ResultTemplate<MysqlScalar>,
) -> Result<serde_json::Value, String> {
    match tpl {
        ResultTemplate::Scalar(s) => mysql_scalar_to_json(s),
        ResultTemplate::Unknown | ResultTemplate::Unit => Ok(serde_json::Value::Null),
        ResultTemplate::Tuple(items) | ResultTemplate::List(items) => items
            .iter()
            .map(render_mysql_template)
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        ResultTemplate::Struct { fields, .. } => {
            let mut obj = serde_json::Map::with_capacity(fields.len());
            for (k, v) in fields {
                obj.insert(k.clone(), render_mysql_template(v)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        ResultTemplate::Enum {
            variant, payload, ..
        } => match payload {
            EnumTemplatePayload::Unit => Ok(serde_json::Value::String(variant.clone())),
            EnumTemplatePayload::Tuple(items) => {
                let inner = if items.len() == 1 {
                    render_mysql_template(&items[0])?
                } else {
                    serde_json::Value::Array(
                        items
                            .iter()
                            .map(render_mysql_template)
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                };
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), inner);
                Ok(serde_json::Value::Object(obj))
            }
            EnumTemplatePayload::Struct(fields) => {
                let mut inner = serde_json::Map::with_capacity(fields.len());
                for (k, v) in fields {
                    inner.insert(k.clone(), render_mysql_template(v)?);
                }
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), serde_json::Value::Object(inner));
                Ok(serde_json::Value::Object(obj))
            }
        },
        ResultTemplate::Query(idx) => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                REL_SLOT_KEY.to_string(),
                serde_json::Value::Number((*idx as u64).into()),
            );
            Ok(serde_json::Value::Object(obj))
        }
    }
}

struct Decimal {
    neg: bool,
    coeff: u128,
    scale: u32,
}

impl Decimal {
    fn is_zero(&self) -> bool {
        self.coeff == 0
    }

    fn coeff_at_scale(&self, target_scale: u32) -> Result<u128, String> {
        let diff = target_scale
            .checked_sub(self.scale)
            .ok_or_else(|| "numeric scale underflow".to_string())?;
        if diff == 0 || self.coeff == 0 {
            return Ok(self.coeff);
        }
        let mul = 10u128
            .checked_pow(diff)
            .ok_or_else(|| "numeric overflow".to_string())?;
        self.coeff
            .checked_mul(mul)
            .ok_or_else(|| "numeric overflow".to_string())
    }

    fn cmp_numeric(&self, other: &Self) -> Ordering {
        if self.coeff == 0 && other.coeff == 0 {
            return Ordering::Equal;
        }
        if self.neg != other.neg {
            return if self.neg {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let mag = if self.coeff == 0 {
            Ordering::Less
        } else if other.coeff == 0 {
            Ordering::Greater
        } else {
            let ad = self.coeff.to_string();
            let bd = other.coeff.to_string();
            let a_exp = ad.len() as i64 - self.scale as i64;
            let b_exp = bd.len() as i64 - other.scale as i64;
            a_exp
                .cmp(&b_exp)
                .then_with(|| ad.trim_end_matches('0').cmp(bd.trim_end_matches('0')))
        };
        if self.neg { mag.reverse() } else { mag }
    }

    fn to_i64_rounded(&self) -> Result<i64, String> {
        let mag = if self.scale == 0 {
            self.coeff
        } else if self.scale >= 39 {
            // 0.5 * 10^39 exceeds u128::MAX, so any representable value has |v| < 0.5.
            0
        } else {
            let div = 10u128.pow(self.scale);
            let q = self.coeff / div;
            let rem = self.coeff % div;
            if rem >= div - rem { q + 1 } else { q }
        };
        if self.neg {
            let max_neg = (i64::MAX as u128) + 1;
            if mag > max_neg {
                Err("numeric value out of range for `int`".to_string())
            } else if mag == max_neg {
                Ok(i64::MIN)
            } else {
                Ok(-(mag as i64))
            }
        } else {
            i64::try_from(mag).map_err(|_| "numeric value out of range for `int`".to_string())
        }
    }

    fn format(&self) -> String {
        let sign = if self.neg && self.coeff != 0 { "-" } else { "" };
        if self.scale == 0 {
            return format!("{sign}{}", self.coeff);
        }
        let digits = self.coeff.to_string();
        let sc = self.scale as usize;
        if digits.len() <= sc {
            format!("{sign}0.{}{digits}", "0".repeat(sc - digits.len()))
        } else {
            let split = digits.len() - sc;
            format!("{sign}{}.{}", &digits[..split], &digits[split..])
        }
    }
}

fn parse_decimal(input: &str) -> Result<Decimal, String> {
    let s = input.trim();
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (mantissa, exp): (&str, i64) = match rest.find(['e', 'E']) {
        Some(idx) => {
            let e = rest[idx + 1..]
                .parse::<i64>()
                .map_err(|_| format!("invalid numeric `{input}`"))?;
            (&rest[..idx], e)
        }
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => {
            if f.contains('.') {
                return Err(format!("invalid numeric `{input}`"));
            }
            (i, f)
        }
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid numeric `{input}`"));
    }
    let mut coeff: u128 = 0;
    for b in int_part.bytes().chain(frac_part.bytes()) {
        coeff = coeff
            .checked_mul(10)
            .and_then(|v| v.checked_add((b - b'0') as u128))
            .ok_or_else(|| format!("numeric `{input}` out of range"))?;
    }
    let frac_len =
        i64::try_from(frac_part.len()).map_err(|_| format!("numeric `{input}` out of range"))?;
    let raw_scale = frac_len
        .checked_sub(exp)
        .ok_or_else(|| format!("numeric `{input}` out of range"))?;
    let scale = if raw_scale >= 0 {
        u32::try_from(raw_scale).map_err(|_| format!("numeric `{input}` out of range"))?
    } else {
        let neg_scale = raw_scale
            .checked_neg()
            .ok_or_else(|| format!("numeric `{input}` out of range"))?;
        let shift =
            u32::try_from(neg_scale).map_err(|_| format!("numeric `{input}` out of range"))?;
        if coeff != 0 {
            let mul = 10u128
                .checked_pow(shift)
                .ok_or_else(|| format!("numeric `{input}` out of range"))?;
            coeff = coeff
                .checked_mul(mul)
                .ok_or_else(|| format!("numeric `{input}` out of range"))?;
        }
        0
    };
    Ok(Decimal {
        neg: neg && coeff != 0,
        coeff,
        scale,
    })
}

fn eval_numeric_binop(op: BinOp, a: &str, b: &str) -> Result<String, String> {
    let da = parse_decimal(a)?;
    let db = parse_decimal(b)?;
    let out = match op {
        BinOp::Add | BinOp::Sub => {
            let scale = da.scale.max(db.scale);
            let sa = da.coeff_at_scale(scale)?;
            let sb = db.coeff_at_scale(scale)?;
            let b_neg = if op == BinOp::Sub {
                !db.neg && db.coeff != 0
            } else {
                db.neg
            };
            let (neg, coeff) = if da.neg == b_neg {
                (da.neg, sa.checked_add(sb).ok_or("numeric overflow")?)
            } else if sa >= sb {
                (da.neg, sa - sb)
            } else {
                (b_neg, sb - sa)
            };
            Decimal {
                neg: neg && coeff != 0,
                coeff,
                scale,
            }
        }
        BinOp::Mul => {
            let scale = da.scale.checked_add(db.scale).ok_or("numeric overflow")?;
            let coeff = da.coeff.checked_mul(db.coeff).ok_or("numeric overflow")?;
            Decimal {
                neg: (da.neg != db.neg) && coeff != 0,
                coeff,
                scale,
            }
        }
        BinOp::Div => {
            if db.is_zero() {
                return Err("division by zero".to_string());
            }
            // Match MySQL's default `div_precision_increment = 4`.
            let result_scale = da.scale.checked_add(4).ok_or("numeric overflow")?;
            let target_a_scale = db
                .scale
                .checked_add(result_scale)
                .ok_or("numeric overflow")?;
            let num = da.coeff_at_scale(target_a_scale)?;
            let q = num / db.coeff;
            let rem = num % db.coeff;
            let coeff = if rem >= db.coeff - rem {
                q.checked_add(1).ok_or("numeric overflow")?
            } else {
                q
            };
            Decimal {
                neg: (da.neg != db.neg) && coeff != 0,
                coeff,
                scale: result_scale,
            }
        }
        BinOp::Mod => {
            if db.is_zero() {
                return Err("division by zero".to_string());
            }
            let scale = da.scale.max(db.scale);
            let sa = da.coeff_at_scale(scale)?;
            let sb = db.coeff_at_scale(scale)?;
            let coeff = sa % sb;
            Decimal {
                neg: da.neg && coeff != 0,
                coeff,
                scale,
            }
        }
        _ => return Err(format!("unsupported numeric op {op}")),
    };
    Ok(out.format())
}

fn temporal_to_numeric_str(kind: &str, s: &str) -> Result<String, String> {
    let trimmed = s.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut seen_dot = false;
    for (i, ch) in trimmed.chars().enumerate() {
        if ch.is_ascii_digit() {
            out.push(ch);
        } else if ch == '.' && !seen_dot {
            seen_dot = true;
            out.push(ch);
        } else if ch == '-' && i == 0 && kind == "time" {
            out.push(ch);
        } else if matches!(ch, '-' | ':' | ' ' | 'T' | 't') {
            continue;
        } else {
            return Err(format!("cannot cast {kind} `{s}` to numeric"));
        }
    }
    if !out.bytes().any(|b| b.is_ascii_digit()) {
        return Err(format!("cannot cast {kind} `{s}` to numeric"));
    }
    Ok(out)
}

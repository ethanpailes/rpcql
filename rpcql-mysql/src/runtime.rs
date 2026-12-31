use crate::dialect::MysqlDialect;
use rpcql_core::{
    BinOp, CompiledModule, Dialect, DialectError, EnumVariantKind, FORMAT_VERSION, HostRuntime,
    Literal, ParamBinding, ParamShape, ParamValue, SchemaMismatchError, SqlQuery, Type, UnOp,
};
use rpcql_interp::{Budgets, EnumPayload, Interpreter, RuntimeError, Value};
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
            (MysqlScalar::Text(a), MysqlScalar::Text(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Blob(a), MysqlScalar::Blob(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Datetime(a), MysqlScalar::Datetime(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Timestamp(a), MysqlScalar::Timestamp(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Date(a), MysqlScalar::Date(b)) => Ok(a.cmp(b)),
            (MysqlScalar::Time(a), MysqlScalar::Time(b)) => Ok(a.cmp(b)),
            _ => Err(format!("cannot compare {left:?} and {right:?}")),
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
        } = MysqlDialect.lower_to_sql(&eval_out.graph, &shapes)?;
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
        }) = MysqlDialect.lower_mod_to_sql(&eval_out.plan, &shapes)?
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

pub(crate) fn check_module_header(module: &CompiledModule) -> Result<(), MysqlError> {
    if module.format_version != FORMAT_VERSION {
        return Err(MysqlError::Module(format!(
            "module format_version {} does not match runtime {FORMAT_VERSION}",
            module.format_version
        )));
    }
    if module.dialect != "mysql" {
        return Err(MysqlError::Module(format!(
            "module targets dialect `{}`, expected `mysql`",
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
                "numeric" => MysqlScalar::Numeric(
                    jv.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| jv.to_string()),
                ),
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
                EnumVariantKind::Unit => EnumPayload::Unit,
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
    for chunk in clean.chunks_exact(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                pad += 1;
            } else {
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

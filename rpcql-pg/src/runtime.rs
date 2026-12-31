use rpcql_core::{
    BinOp, CompiledModule, EnumVariantKind, HostRuntime, Literal, ScriptQuery, Type, UnOp,
};
use rpcql_interp::{EnumPayload, Value};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::IpAddr;

/// Scalar value representation for PostgreSQL (shared across `rpcql-pg-ext` and client runtimes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PgScalar {
    Bool(bool),
    Int(i64),
    Float8(f64),
    Numeric(String),
    Text(String),
    Bytea(Vec<u8>),
    Uuid(String),
    Timestamp(String),
    Timestamptz(String),
    Date(String),
    Time(String),
    Interval(String),
    Json(String),
    Jsonb(String),
    Inet(String),
    Opaque { ty: String, value: String },
}

/// `HostRuntime` implementation for PostgreSQL scalar types.
#[derive(Debug, Default, Clone, Copy)]
pub struct PgRuntime;

impl HostRuntime for PgRuntime {
    type Scalar = PgScalar;

    fn from_literal(&self, lit: &Literal) -> Result<Self::Scalar, String> {
        match lit {
            Literal::Bool(b) => Ok(PgScalar::Bool(*b)),
            Literal::Int(i) => Ok(PgScalar::Int(*i)),
            Literal::Float(f) => Ok(PgScalar::Float8(*f)),
            Literal::String(s) => Ok(PgScalar::Text(s.clone())),
            Literal::Unknown | Literal::Unit => Err("not a scalar literal".to_string()),
        }
    }

    fn as_bool(&self, val: &Self::Scalar) -> Option<bool> {
        match val {
            PgScalar::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_int(&self, val: &Self::Scalar) -> Option<i64> {
        match val {
            PgScalar::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn eval_unop(&self, op: UnOp, val: &Self::Scalar) -> Result<Self::Scalar, String> {
        match (op, val) {
            (UnOp::Neg, PgScalar::Int(i)) => i
                .checked_neg()
                .map(PgScalar::Int)
                .ok_or_else(|| "integer overflow".to_string()),
            (UnOp::Neg, PgScalar::Float8(f)) => Ok(PgScalar::Float8(-f)),
            (UnOp::Neg, PgScalar::Numeric(s)) => {
                let d = parse_numeric_parts(s)?;
                let int_s = if d.int_digits.is_empty() {
                    "0"
                } else {
                    &d.int_digits
                };
                let sign = if !d.neg && !d.is_zero() { "-" } else { "" };
                if d.frac_digits.is_empty() {
                    Ok(PgScalar::Numeric(format!("{sign}{int_s}")))
                } else {
                    Ok(PgScalar::Numeric(format!("{sign}{int_s}.{}", d.frac_digits)))
                }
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
            (PgScalar::Int(a), PgScalar::Int(b)) => {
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
                Ok(PgScalar::Int(r))
            }
            (PgScalar::Float8(a), PgScalar::Float8(b)) => {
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
                Ok(PgScalar::Float8(r))
            }
            (PgScalar::Numeric(a), PgScalar::Numeric(b)) => {
                eval_numeric_binop(op, a, b).map(PgScalar::Numeric)
            }
            _ => Err(format!(
                "unsupported script-phase binop {op} on {left:?} and {right:?}"
            )),
        }
    }

    fn cmp_scalar(&self, left: &Self::Scalar, right: &Self::Scalar) -> Result<Ordering, String> {
        match (left, right) {
            (PgScalar::Bool(a), PgScalar::Bool(b)) => Ok(a.cmp(b)),
            (PgScalar::Int(a), PgScalar::Int(b)) => Ok(a.cmp(b)),
            (PgScalar::Float8(a), PgScalar::Float8(b)) => a
                .partial_cmp(b)
                .ok_or_else(|| "cannot compare NaN".to_string()),
            (PgScalar::Text(a), PgScalar::Text(b)) => Ok(a.cmp(b)),
            (PgScalar::Bytea(a), PgScalar::Bytea(b)) => Ok(a.cmp(b)),
            (PgScalar::Uuid(a), PgScalar::Uuid(b)) => Ok(a.cmp(b)),
            (PgScalar::Date(a), PgScalar::Date(b)) => Ok(a.cmp(b)),
            (PgScalar::Time(a), PgScalar::Time(b)) => Ok(a.cmp(b)),
            (PgScalar::Timestamp(a), PgScalar::Timestamp(b)) => Ok(a.cmp(b)),
            (PgScalar::Timestamptz(a), PgScalar::Timestamptz(b)) => Ok(a.cmp(b)),
            (PgScalar::Numeric(a), PgScalar::Numeric(b)) => {
                Ok(cmp_decimal(&parse_numeric_parts(a)?, &parse_numeric_parts(b)?))
            }
            (PgScalar::Interval(a), PgScalar::Interval(b)) => {
                Ok(parse_interval_micros(a)?.cmp(&parse_interval_micros(b)?))
            }
            (PgScalar::Jsonb(a), PgScalar::Jsonb(b)) => cmp_jsonb(a, b),
            (PgScalar::Inet(a), PgScalar::Inet(b)) => cmp_inet(a, b),
            _ => Err(format!("cannot compare {left:?} and {right:?}")),
        }
    }

    fn eval_cast(
        &self,
        val: &Self::Scalar,
        to: &rpcql_core::ScalarType,
    ) -> Result<Self::Scalar, String> {
        match (val, to.as_str()) {
            (PgScalar::Bool(b), "bool") => Ok(PgScalar::Bool(*b)),
            (PgScalar::Int(i), "int") => Ok(PgScalar::Int(*i)),
            (PgScalar::Float8(f), "float8") => Ok(PgScalar::Float8(*f)),
            (PgScalar::Numeric(s), "numeric") => Ok(PgScalar::Numeric(s.clone())),
            (PgScalar::Text(s), "text") => Ok(PgScalar::Text(s.clone())),
            (PgScalar::Bytea(b), "bytea") => Ok(PgScalar::Bytea(b.clone())),
            (PgScalar::Uuid(s), "uuid") => Ok(PgScalar::Uuid(s.clone())),
            (PgScalar::Timestamp(s), "timestamp") => Ok(PgScalar::Timestamp(s.clone())),
            (PgScalar::Timestamptz(s), "timestamptz") => Ok(PgScalar::Timestamptz(s.clone())),
            (PgScalar::Date(s), "date") => Ok(PgScalar::Date(s.clone())),
            (PgScalar::Time(s), "time") => Ok(PgScalar::Time(s.clone())),
            (PgScalar::Interval(s), "interval") => Ok(PgScalar::Interval(s.clone())),
            (PgScalar::Json(s), "json") => Ok(PgScalar::Json(s.clone())),
            (PgScalar::Jsonb(s), "jsonb") => Ok(PgScalar::Jsonb(s.clone())),
            (PgScalar::Inet(s), "inet") => Ok(PgScalar::Inet(s.clone())),
            (PgScalar::Opaque { ty, value }, other) if ty == other => Ok(PgScalar::Opaque {
                ty: ty.clone(),
                value: value.clone(),
            }),
            // Widening / text parsing into dialect-specific PostgreSQL scalar representations.
            (PgScalar::Text(s), "uuid") => Ok(PgScalar::Uuid(s.clone())),
            (PgScalar::Text(s), "numeric") => Ok(PgScalar::Numeric(s.clone())),
            (PgScalar::Text(s), "timestamp") => Ok(PgScalar::Timestamp(s.clone())),
            (PgScalar::Text(s), "timestamptz") => Ok(PgScalar::Timestamptz(s.clone())),
            (PgScalar::Text(s), "date") => Ok(PgScalar::Date(s.clone())),
            (PgScalar::Text(s), "time") => Ok(PgScalar::Time(s.clone())),
            (PgScalar::Text(s), "interval") => Ok(PgScalar::Interval(s.clone())),
            (PgScalar::Text(s), "json") => Ok(PgScalar::Json(s.clone())),
            (PgScalar::Text(s), "jsonb") => Ok(PgScalar::Jsonb(s.clone())),
            (PgScalar::Text(s), "inet") => Ok(PgScalar::Inet(s.clone())),
            (PgScalar::Json(s), "jsonb") => Ok(PgScalar::Jsonb(s.clone())),
            (PgScalar::Jsonb(s), "json") => Ok(PgScalar::Json(s.clone())),
            (PgScalar::Date(s), "timestamp") => {
                Ok(PgScalar::Timestamp(format!("{} 00:00:00", s.trim())))
            }
            (PgScalar::Date(s), "timestamptz") => {
                Ok(PgScalar::Timestamptz(format!("{} 00:00:00+00", s.trim())))
            }
            (PgScalar::Timestamp(s), "date") | (PgScalar::Timestamptz(s), "date") => {
                let (date, _) = split_timestamp_date_time(s)?;
                Ok(PgScalar::Date(date.to_string()))
            }
            (PgScalar::Timestamp(s), "timestamptz") => {
                Ok(PgScalar::Timestamptz(format!("{}+00", s.trim())))
            }
            (PgScalar::Timestamp(s), "time") => {
                let (_, time) = split_timestamp_date_time(s)?;
                Ok(PgScalar::Time(time.trim().to_string()))
            }
            (PgScalar::Timestamptz(s), "timestamp") => {
                let (date, time) = split_timestamp_date_time(s)?;
                Ok(PgScalar::Timestamp(format!(
                    "{date} {}",
                    strip_tz_suffix(time)
                )))
            }
            (PgScalar::Timestamptz(s), "time") => {
                let (_, time) = split_timestamp_date_time(s)?;
                Ok(PgScalar::Time(strip_tz_suffix(time).to_string()))
            }
            (PgScalar::Time(s), "interval") => Ok(PgScalar::Interval(s.trim().to_string())),
            (PgScalar::Interval(s), "time") => Ok(PgScalar::Time(s.trim().to_string())),
            (PgScalar::Int(i), "numeric") => Ok(PgScalar::Numeric(i.to_string())),
            (PgScalar::Float8(f), "numeric") => Ok(PgScalar::Numeric(f.to_string())),
            (PgScalar::Int(i), "float8") => Ok(PgScalar::Float8(*i as f64)),
            (PgScalar::Numeric(s), "float8") | (PgScalar::Text(s), "float8") => s
                .trim()
                .parse::<f64>()
                .map(PgScalar::Float8)
                .map_err(|e| format!("cannot cast `{s}` to `float8`: {e}")),
            (PgScalar::Float8(f), "int") => {
                if !f.is_finite() {
                    return Err(format!("cannot cast non-finite float8 `{f}` to `int`"));
                }
                let rounded = f.round_ties_even();
                // `i64::MIN` (-2^63) is exact in f64; `i64::MAX` rounds up to 2^63, so require `< 2^63`.
                if !(rounded >= -9_223_372_036_854_775_808.0
                    && rounded < 9_223_372_036_854_775_808.0)
                {
                    return Err(format!("float8 `{f}` out of range for `int`"));
                }
                Ok(PgScalar::Int(rounded as i64))
            }
            (PgScalar::Numeric(s), "int") => {
                decimal_to_i64(&parse_numeric_parts(s)?).map(PgScalar::Int)
            }
            (PgScalar::Text(s), "int") => s
                .trim()
                .parse::<i64>()
                .map(PgScalar::Int)
                .map_err(|e| format!("cannot cast `{s}` to `int`: {e}")),
            (PgScalar::Text(s), "bool") => match s.trim().to_ascii_lowercase().as_str() {
                "t" | "tr" | "tru" | "true" | "y" | "ye" | "yes" | "on" | "1" => {
                    Ok(PgScalar::Bool(true))
                }
                "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0" => {
                    Ok(PgScalar::Bool(false))
                }
                _ => Err(format!("cannot cast `{s}` to `bool`")),
            },
            (PgScalar::Text(s), "bytea") => {
                if let Some(hex) = s.strip_prefix("\\x").or_else(|| s.strip_prefix("\\X")) {
                    decode_hex(hex).map(PgScalar::Bytea)
                } else {
                    Ok(PgScalar::Bytea(s.as_bytes().to_vec()))
                }
            }
            (PgScalar::Bool(b), "text") => Ok(PgScalar::Text(b.to_string())),
            (PgScalar::Int(i), "text") => Ok(PgScalar::Text(i.to_string())),
            (PgScalar::Float8(f), "text") => Ok(PgScalar::Text(f.to_string())),
            (
                PgScalar::Numeric(s)
                | PgScalar::Uuid(s)
                | PgScalar::Timestamp(s)
                | PgScalar::Timestamptz(s)
                | PgScalar::Date(s)
                | PgScalar::Time(s)
                | PgScalar::Interval(s)
                | PgScalar::Json(s)
                | PgScalar::Jsonb(s)
                | PgScalar::Inet(s)
                | PgScalar::Opaque { value: s, .. },
                "text",
            ) => Ok(PgScalar::Text(s.clone())),
            (PgScalar::Bytea(b), "text") => {
                let mut hex = String::with_capacity(2 + b.len() * 2);
                hex.push_str("\\x");
                for byte in b {
                    let _ = write!(hex, "{byte:02x}");
                }
                Ok(PgScalar::Text(hex))
            }
            _ => Err(format!("cannot cast {val:?} to `{to}`")),
        }
    }
}

/// Decodes positional JSON array arguments (from generated SQL wrapper `jsonb_build_array(...)`)
/// into typed `rpcql_interp::Value<PgScalar>` values matching `query.named_params`.
pub fn decode_query_args_json(
    module: &CompiledModule,
    query: &ScriptQuery,
    json: &serde_json::Value,
) -> Result<Vec<Value<PgScalar>>, String> {
    decode_named_args_json(module, "query", &query.name, &query.named_params, json)
}

/// Decodes positional JSON array arguments into typed `Value<PgScalar>` values matching `modify.named_params`.
pub fn decode_mod_args_json(
    module: &CompiledModule,
    modify: &rpcql_core::ScriptMod,
    json: &serde_json::Value,
) -> Result<Vec<Value<PgScalar>>, String> {
    decode_named_args_json(module, "modify", &modify.name, &modify.named_params, json)
}

fn decode_named_args_json(
    module: &CompiledModule,
    kind: &str,
    name: &str,
    named_params: &[(String, Type)],
    json: &serde_json::Value,
) -> Result<Vec<Value<PgScalar>>, String> {
    let arr = json
        .as_array()
        .ok_or_else(|| "expected JSON array of positional query arguments".to_string())?;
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
        .map(|((_, ty), jv)| decode_value(module, ty, jv))
        .collect()
}

pub fn decode_value(
    module: &CompiledModule,
    ty: &Type,
    jv: &serde_json::Value,
) -> Result<Value<PgScalar>, String> {
    if jv.is_null() {
        return match ty {
            Type::Maybe(_) => Ok(Value::Unknown),
            Type::Unit => Ok(Value::Unit),
            Type::Scalar(s) if s.as_str() == "json" => {
                Ok(Value::Scalar(PgScalar::Json("null".to_string())))
            }
            Type::Scalar(s) if s.as_str() == "jsonb" => {
                Ok(Value::Scalar(PgScalar::Jsonb("null".to_string())))
            }
            _ => Err(format!("null provided for non-null type `{ty}`")),
        };
    }
    match ty {
        Type::Maybe(inner) => decode_value(module, inner, jv),
        Type::Unit => Err(format!("expected JSON null for `Unit`, got {jv}")),
        Type::Scalar(s) => Ok(Value::Scalar(decode_scalar(s.as_str(), jv)?)),
        Type::List(inner) => {
            let arr = jv
                .as_array()
                .ok_or_else(|| format!("expected JSON array for `{ty}`"))?;
            let items = arr
                .iter()
                .map(|it| decode_value(module, inner, it))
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
                .map(|(t, it)| decode_value(module, t, it))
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
                    Some(fv) => decode_value(module, &fty, fv)?,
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
            // Externally tagged JSON (matches serde's default): `"Unit"` or `{"Variant": payload}`.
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
                    return Err(format!(
                        "unit variant `{name}::{vname}` does not take a payload"
                    ));
                }
                EnumVariantKind::Tuple(ts) if ts.len() == 1 => {
                    let t = ts[0].substitute(args);
                    EnumPayload::Tuple(vec![decode_value(module, &t, payload_jv)?])
                }
                EnumVariantKind::Tuple(ts) => {
                    let arr = payload_jv
                        .as_array()
                        .ok_or_else(|| format!("expected array payload for `{name}::{vname}`"))?;
                    if arr.len() != ts.len() {
                        return Err(format!(
                            "variant `{name}::{vname}` expects {} field(s), found {}",
                            ts.len(),
                            arr.len()
                        ));
                    }
                    let items = ts
                        .iter()
                        .zip(arr.iter())
                        .map(|(t, it)| decode_value(module, &t.substitute(args), it))
                        .collect::<Result<Vec<_>, _>>()?;
                    EnumPayload::Tuple(items)
                }
                EnumVariantKind::Struct(fs) => {
                    let fobj = payload_jv
                        .as_object()
                        .ok_or_else(|| format!("expected object payload for `{name}::{vname}`"))?;
                    let mut map = BTreeMap::new();
                    for f in fs {
                        let fty = f.ty.substitute(args);
                        let val = match fobj.get(&f.name) {
                            Some(fv) => decode_value(module, &fty, fv)?,
                            None if fty.is_maybe() => Value::Unknown,
                            None => {
                                return Err(format!(
                                    "missing field `{}` in variant `{name}::{vname}`",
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
        other => Err(format!("cannot decode non-RPC type `{other}` from JSON")),
    }
}

fn decode_scalar(name: &str, jv: &serde_json::Value) -> Result<PgScalar, String> {
    match name {
        "bool" => jv
            .as_bool()
            .map(PgScalar::Bool)
            .ok_or_else(|| format!("expected bool, got {jv}")),
        "int" => jv
            .as_i64()
            .map(PgScalar::Int)
            .ok_or_else(|| format!("expected int, got {jv}")),
        "float8" => jv
            .as_f64()
            .map(PgScalar::Float8)
            .ok_or_else(|| format!("expected float8, got {jv}")),
        "text" => jv
            .as_str()
            .map(|s| PgScalar::Text(s.to_string()))
            .ok_or_else(|| format!("expected text, got {jv}")),
        "numeric" => {
            if let Some(s) = jv.as_str() {
                Ok(PgScalar::Numeric(s.to_string()))
            } else if jv.is_number() {
                Ok(PgScalar::Numeric(jv.to_string()))
            } else {
                Err(format!("expected numeric string or number, got {jv}"))
            }
        }
        "uuid" => jv
            .as_str()
            .map(|s| PgScalar::Uuid(s.to_string()))
            .ok_or_else(|| format!("expected uuid string, got {jv}")),
        "timestamp" => jv
            .as_str()
            .map(|s| PgScalar::Timestamp(s.to_string()))
            .ok_or_else(|| format!("expected timestamp string, got {jv}")),
        "timestamptz" => jv
            .as_str()
            .map(|s| PgScalar::Timestamptz(s.to_string()))
            .ok_or_else(|| format!("expected timestamptz string, got {jv}")),
        "date" => jv
            .as_str()
            .map(|s| PgScalar::Date(s.to_string()))
            .ok_or_else(|| format!("expected date string, got {jv}")),
        "time" => jv
            .as_str()
            .map(|s| PgScalar::Time(s.to_string()))
            .ok_or_else(|| format!("expected time string, got {jv}")),
        "interval" => jv
            .as_str()
            .map(|s| PgScalar::Interval(s.to_string()))
            .ok_or_else(|| format!("expected interval string, got {jv}")),
        "inet" => jv
            .as_str()
            .map(|s| PgScalar::Inet(s.to_string()))
            .ok_or_else(|| format!("expected inet string, got {jv}")),
        "json" => Ok(PgScalar::Json(jv.to_string())),
        "jsonb" => Ok(PgScalar::Jsonb(jv.to_string())),
        "bytea" => {
            if let Some(arr) = jv.as_array() {
                let bytes = arr
                    .iter()
                    .map(|b| {
                        b.as_u64()
                            .and_then(|n| u8::try_from(n).ok())
                            .ok_or_else(|| "invalid byte in bytea array".to_string())
                    })
                    .collect::<Result<Vec<u8>, _>>()?;
                Ok(PgScalar::Bytea(bytes))
            } else if let Some(s) = jv.as_str() {
                if let Some(hex) = s.strip_prefix("\\x").or_else(|| s.strip_prefix("\\X")) {
                    Ok(PgScalar::Bytea(decode_hex(hex)?))
                } else {
                    Ok(PgScalar::Bytea(s.as_bytes().to_vec()))
                }
            } else {
                Err(format!("expected bytea, got {jv}"))
            }
        }
        other => Ok(PgScalar::Opaque {
            ty: other.to_string(),
            value: jv
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| jv.to_string()),
        }),
    }
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err(format!("invalid bytea hex string (odd length): `{hex}`"));
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])
            .ok_or_else(|| format!("invalid hex digit in bytea: `{}`", pair[0] as char))?;
        let lo = hex_nibble(pair[1])
            .ok_or_else(|| format!("invalid hex digit in bytea: `{}`", pair[1] as char))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn split_timestamp_date_time(s: &str) -> Result<(&str, &str), String> {
    let trimmed = s.trim();
    trimmed
        .split_once(' ')
        .or_else(|| trimmed.split_once('T'))
        .ok_or_else(|| format!("cannot split timestamp `{s}` into date and time"))
}

fn strip_tz_suffix(time: &str) -> &str {
    let t = time.trim();
    if let Some(rest) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        return rest.trim_end();
    }
    if let Some(idx) = t.rfind(['+', '-']) {
        return t[..idx].trim_end();
    }
    t
}

struct DecimalParts {
    neg: bool,
    int_digits: String,
    frac_digits: String,
}

impl DecimalParts {
    fn is_zero(&self) -> bool {
        self.int_digits.is_empty() && self.frac_digits.bytes().all(|b| b == b'0')
    }

    fn scale(&self) -> usize {
        self.frac_digits.len()
    }

    fn to_u128_scaled(&self, target_scale: usize) -> Option<u128> {
        let extra = target_scale.checked_sub(self.frac_digits.len())?;
        let mut val: u128 = 0;
        for b in self.int_digits.bytes().chain(self.frac_digits.bytes()) {
            val = val.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
        }
        for _ in 0..extra {
            val = val.checked_mul(10)?;
        }
        Some(val)
    }
}

fn parse_numeric_parts(raw: &str) -> Result<DecimalParts, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("invalid numeric `{raw}`"));
    }
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (mantissa, exp): (&str, i32) = match rest.find(['e', 'E']) {
        Some(idx) => {
            let e = rest[idx + 1..]
                .parse::<i32>()
                .map_err(|_| format!("invalid numeric `{raw}`"))?;
            if e.unsigned_abs() > 10_000 {
                return Err(format!("numeric exponent out of range in `{raw}`"));
            }
            (&rest[..idx], e)
        }
        None => (rest, 0),
    };
    let (int_raw, frac_raw) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if (int_raw.is_empty() && frac_raw.is_empty())
        || !int_raw.bytes().all(|b| b.is_ascii_digit())
        || !frac_raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid numeric `{raw}`"));
    }
    let combined = format!("{int_raw}{frac_raw}");
    let dec_pos = int_raw.len() as i64 + i64::from(exp);
    let (int_part, frac_part) = if dec_pos <= 0 {
        let pad = "0".repeat((-dec_pos) as usize);
        (String::new(), format!("{pad}{combined}"))
    } else if (dec_pos as usize) >= combined.len() {
        let pad = "0".repeat(dec_pos as usize - combined.len());
        (format!("{combined}{pad}"), String::new())
    } else {
        let split = dec_pos as usize;
        (combined[..split].to_string(), combined[split..].to_string())
    };
    let int_digits = int_part.trim_start_matches('0').to_string();
    let mut parts = DecimalParts {
        neg,
        int_digits,
        frac_digits: frac_part,
    };
    if parts.is_zero() {
        parts.neg = false;
    }
    Ok(parts)
}

fn cmp_decimal(a: &DecimalParts, b: &DecimalParts) -> Ordering {
    match (a.is_zero(), b.is_zero()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return if b.neg { Ordering::Greater } else { Ordering::Less },
        (false, true) => return if a.neg { Ordering::Less } else { Ordering::Greater },
        (false, false) => {}
    }
    if a.neg != b.neg {
        return if a.neg {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let mag_ord = a
        .int_digits
        .len()
        .cmp(&b.int_digits.len())
        .then_with(|| a.int_digits.cmp(&b.int_digits))
        .then_with(|| {
            a.frac_digits
                .trim_end_matches('0')
                .cmp(b.frac_digits.trim_end_matches('0'))
        });
    if a.neg { mag_ord.reverse() } else { mag_ord }
}

fn decimal_to_i64(d: &DecimalParts) -> Result<i64, String> {
    let mut mag: u64 = if d.int_digits.is_empty() {
        0
    } else {
        d.int_digits
            .parse::<u64>()
            .map_err(|_| "bigint out of range".to_string())?
    };
    // Match PostgreSQL `numeric::bigint` (round half away from zero).
    if d.frac_digits
        .as_bytes()
        .first()
        .copied()
        .is_some_and(|b| b >= b'5')
    {
        mag = mag
            .checked_add(1)
            .ok_or_else(|| "bigint out of range".to_string())?;
    }
    if d.neg && mag > 0 {
        const MIN_MAG: u64 = (i64::MAX as u64) + 1;
        if mag > MIN_MAG {
            return Err("bigint out of range".to_string());
        }
        if mag == MIN_MAG {
            Ok(i64::MIN)
        } else {
            Ok(-(mag as i64))
        }
    } else {
        i64::try_from(mag).map_err(|_| "bigint out of range".to_string())
    }
}

fn format_decimal(neg: bool, mag: u128, scale: usize) -> String {
    let prefix = if neg && mag > 0 { "-" } else { "" };
    let s = mag.to_string();
    if scale == 0 {
        return format!("{prefix}{s}");
    }
    if s.len() <= scale {
        let zeros = "0".repeat(scale - s.len());
        format!("{prefix}0.{zeros}{s}")
    } else {
        let split = s.len() - scale;
        format!("{prefix}{}.{}", &s[..split], &s[split..])
    }
}

fn eval_numeric_binop(op: BinOp, a_raw: &str, b_raw: &str) -> Result<String, String> {
    let a = parse_numeric_parts(a_raw)?;
    let b = parse_numeric_parts(b_raw)?;
    let overflow = || "numeric overflow".to_string();
    match op {
        BinOp::Add | BinOp::Sub => {
            let scale = a.scale().max(b.scale());
            let am = a.to_u128_scaled(scale).ok_or_else(overflow)?;
            let bm = b.to_u128_scaled(scale).ok_or_else(overflow)?;
            let b_neg = if matches!(op, BinOp::Sub) && !b.is_zero() {
                !b.neg
            } else {
                b.neg
            };
            let (neg, mag) = if a.neg == b_neg {
                (a.neg, am.checked_add(bm).ok_or_else(overflow)?)
            } else if am >= bm {
                (a.neg, am - bm)
            } else {
                (b_neg, bm - am)
            };
            Ok(format_decimal(neg, mag, scale))
        }
        BinOp::Mul => {
            let scale = a.scale() + b.scale();
            let am = a.to_u128_scaled(a.scale()).ok_or_else(overflow)?;
            let bm = b.to_u128_scaled(b.scale()).ok_or_else(overflow)?;
            let mag = am.checked_mul(bm).ok_or_else(overflow)?;
            Ok(format_decimal(a.neg ^ b.neg, mag, scale))
        }
        BinOp::Div => {
            if b.is_zero() {
                return Err("division by zero".to_string());
            }
            let scale = a.scale().max(b.scale());
            let am = a.to_u128_scaled(scale).ok_or_else(overflow)?;
            let bm = b.to_u128_scaled(scale).ok_or_else(overflow)?;
            let mut scaled_am = am;
            let mut extra = 0usize;
            while extra < 16 {
                if let Some(next) = scaled_am.checked_mul(10) {
                    scaled_am = next;
                    extra += 1;
                } else {
                    break;
                }
            }
            let mut q = scaled_am / bm;
            let rem = scaled_am % bm;
            if rem >= bm - rem {
                q = q.checked_add(1).ok_or_else(overflow)?;
            }
            let formatted = format_decimal(a.neg ^ b.neg, q, extra);
            if extra > 0 {
                Ok(formatted
                    .trim_end_matches('0')
                    .trim_end_matches('.')
                    .to_string())
            } else {
                Ok(formatted)
            }
        }
        BinOp::Mod => {
            if b.is_zero() {
                return Err("division by zero".to_string());
            }
            let scale = a.scale().max(b.scale());
            let am = a.to_u128_scaled(scale).ok_or_else(overflow)?;
            let bm = b.to_u128_scaled(scale).ok_or_else(overflow)?;
            Ok(format_decimal(a.neg, am % bm, scale))
        }
        _ => Err(format!("unsupported numeric op {op}")),
    }
}

fn parse_hms_micros(tok: &str, raw: &str) -> Result<i128, String> {
    let (neg, rest) = if let Some(r) = tok.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = tok.strip_prefix('+') {
        (false, r)
    } else {
        (false, tok)
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(format!("invalid interval `{raw}`"));
    }
    let hours: i128 = parts[0]
        .parse()
        .map_err(|_| format!("invalid interval `{raw}`"))?;
    let mins: i128 = parts[1]
        .parse()
        .map_err(|_| format!("invalid interval `{raw}`"))?;
    let sec_micros: i128 = if parts.len() == 3 {
        let secs: f64 = parts[2]
            .parse()
            .map_err(|_| format!("invalid interval `{raw}`"))?;
        if !secs.is_finite() {
            return Err(format!("invalid interval `{raw}`"));
        }
        (secs * 1_000_000.0).round() as i128
    } else {
        0
    };
    let total = hours
        .checked_mul(3_600_000_000)
        .and_then(|v| v.checked_add(mins.checked_mul(60_000_000)?))
        .and_then(|v| v.checked_add(sec_micros))
        .ok_or_else(|| format!("interval overflow in `{raw}`"))?;
    Ok(if neg { -total } else { total })
}

fn parse_interval_micros(raw: &str) -> Result<i128, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("invalid interval `{raw}`"));
    }
    let mut total_micros: i128 = 0;
    let mut tokens = s.split_whitespace().peekable();
    let mut ago = false;
    let mut saw_any = false;
    while let Some(tok) = tokens.next() {
        if tok.eq_ignore_ascii_case("ago") && tokens.peek().is_none() && saw_any {
            ago = true;
            break;
        }
        if tok.contains(':') {
            let m = parse_hms_micros(tok, raw)?;
            total_micros = total_micros
                .checked_add(m)
                .ok_or_else(|| format!("interval overflow in `{raw}`"))?;
            saw_any = true;
            continue;
        }
        let val: f64 = tok
            .parse()
            .map_err(|_| format!("invalid interval `{raw}`"))?;
        if !val.is_finite() {
            return Err(format!("invalid interval `{raw}`"));
        }
        let unit = tokens
            .next()
            .ok_or_else(|| format!("invalid interval `{raw}`"))?;
        let unit_lower = unit.trim_end_matches(',').to_ascii_lowercase();
        // Match PostgreSQL `interval_cmp_value`: 1 month = 30 days, 1 day = 24 hours.
        let factor: f64 = match unit_lower.as_str() {
            "y" | "yr" | "yrs" | "year" | "years" => 12.0 * 30.0 * 86_400.0 * 1_000_000.0,
            "mon" | "mons" | "month" | "months" => 30.0 * 86_400.0 * 1_000_000.0,
            "w" | "wk" | "wks" | "week" | "weeks" => 7.0 * 86_400.0 * 1_000_000.0,
            "d" | "day" | "days" => 86_400.0 * 1_000_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0 * 1_000_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0 * 1_000_000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000_000.0,
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1_000.0,
            "us" | "usec" | "usecs" | "microsecond" | "microseconds" => 1.0,
            _ => return Err(format!("invalid interval `{raw}`")),
        };
        let prod = val * factor;
        if !prod.is_finite() || prod.abs() >= (i128::MAX as f64) {
            return Err(format!("interval overflow in `{raw}`"));
        }
        total_micros = total_micros
            .checked_add(prod.round() as i128)
            .ok_or_else(|| format!("interval overflow in `{raw}`"))?;
        saw_any = true;
    }
    if !saw_any {
        return Err(format!("invalid interval `{raw}`"));
    }
    Ok(if ago { -total_micros } else { total_micros })
}

fn cmp_jsonb_val(a: &serde_json::Value, b: &serde_json::Value) -> Ordering {
    use serde_json::Value as J;
    fn rank(v: &J) -> u8 {
        match v {
            J::Null => 0,
            J::String(_) => 1,
            J::Number(_) => 2,
            J::Bool(_) => 3,
            J::Array(_) => 4,
            J::Object(_) => 5,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (J::Null, J::Null) => Ordering::Equal,
        (J::String(x), J::String(y)) => x.cmp(y),
        (J::Number(x), J::Number(y)) => match (
            parse_numeric_parts(&x.to_string()),
            parse_numeric_parts(&y.to_string()),
        ) {
            (Ok(dx), Ok(dy)) => cmp_decimal(&dx, &dy),
            _ => x
                .as_f64()
                .zip(y.as_f64())
                .and_then(|(fx, fy)| fx.partial_cmp(&fy))
                .unwrap_or(Ordering::Equal),
        },
        (J::Bool(x), J::Bool(y)) => x.cmp(y),
        (J::Array(xs), J::Array(ys)) => {
            for (x, y) in xs.iter().zip(ys.iter()) {
                let ord = cmp_jsonb_val(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            xs.len().cmp(&ys.len())
        }
        (J::Object(xs), J::Object(ys)) => {
            if xs.len() != ys.len() {
                return xs.len().cmp(&ys.len());
            }
            let mut kx: Vec<&String> = xs.keys().collect();
            let mut ky: Vec<&String> = ys.keys().collect();
            kx.sort_by(|x, y| x.len().cmp(&y.len()).then_with(|| x.cmp(y)));
            ky.sort_by(|x, y| x.len().cmp(&y.len()).then_with(|| x.cmp(y)));
            for (a_k, b_k) in kx.into_iter().zip(ky) {
                let kord = a_k.len().cmp(&b_k.len()).then_with(|| a_k.cmp(b_k));
                if kord != Ordering::Equal {
                    return kord;
                }
                let vord = cmp_jsonb_val(
                    xs.get(a_k.as_str()).unwrap(),
                    ys.get(b_k.as_str()).unwrap(),
                );
                if vord != Ordering::Equal {
                    return vord;
                }
            }
            Ordering::Equal
        }
        _ => unreachable!(),
    }
}

fn cmp_jsonb(a: &str, b: &str) -> Result<Ordering, String> {
    let ja: serde_json::Value =
        serde_json::from_str(a).map_err(|e| format!("invalid jsonb `{a}`: {e}"))?;
    let jb: serde_json::Value =
        serde_json::from_str(b).map_err(|e| format!("invalid jsonb `{b}`: {e}"))?;
    Ok(cmp_jsonb_val(&ja, &jb))
}

fn parse_inet(raw: &str) -> Result<(u8, u128, u8), String> {
    let s = raw.trim();
    let (addr_str, prefix_opt) = match s.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (s, None),
    };
    let addr: IpAddr = addr_str
        .parse()
        .map_err(|_| format!("invalid inet `{raw}`"))?;
    match addr {
        IpAddr::V4(v4) => {
            let bits = match prefix_opt {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&n| n <= 32)
                    .ok_or_else(|| format!("invalid inet prefix in `{raw}`"))?,
                None => 32,
            };
            Ok((0, u128::from(u32::from(v4)), bits))
        }
        IpAddr::V6(v6) => {
            let bits = match prefix_opt {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&n| n <= 128)
                    .ok_or_else(|| format!("invalid inet prefix in `{raw}`"))?,
                None => 128,
            };
            Ok((1, u128::from(v6), bits))
        }
    }
}

fn cmp_inet(a: &str, b: &str) -> Result<Ordering, String> {
    let (fam_a, addr_a, len_a) = parse_inet(a)?;
    let (fam_b, addr_b, len_b) = parse_inet(b)?;
    if fam_a != fam_b {
        return Ok(fam_a.cmp(&fam_b));
    }
    let width: u8 = if fam_a == 0 { 32 } else { 128 };
    let min_len = len_a.min(len_b);
    let net_a = if min_len == 0 {
        0
    } else {
        addr_a >> (width - min_len)
    };
    let net_b = if min_len == 0 {
        0
    } else {
        addr_b >> (width - min_len)
    };
    Ok(net_a
        .cmp(&net_b)
        .then_with(|| len_a.cmp(&len_b))
        .then_with(|| addr_a.cmp(&addr_b)))
}

use rpcql_core::{
    BinOp, CompiledModule, EnumVariantKind, HostRuntime, Literal, ScriptQuery, Type, UnOp,
};
use rpcql_interp::{EnumPayload, Value};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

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
            (PgScalar::Int(i), "numeric") => Ok(PgScalar::Numeric(i.to_string())),
            (PgScalar::Float8(f), "numeric") => Ok(PgScalar::Numeric(f.to_string())),
            (PgScalar::Int(i), "float8") => Ok(PgScalar::Float8(*i as f64)),
            (PgScalar::Numeric(s), "float8") | (PgScalar::Text(s), "float8") => s
                .trim()
                .parse::<f64>()
                .map(PgScalar::Float8)
                .map_err(|e| format!("cannot cast `{s}` to `float8`: {e}")),
            (PgScalar::Bool(b), "int") => Ok(PgScalar::Int(i64::from(*b))),
            (PgScalar::Float8(f), "int") => Ok(PgScalar::Int(*f as i64)),
            (PgScalar::Numeric(s), "int") | (PgScalar::Text(s), "int") => s
                .trim()
                .parse::<i64>()
                .map(PgScalar::Int)
                .map_err(|e| format!("cannot cast `{s}` to `int`: {e}")),
            (PgScalar::Int(i), "bool") => Ok(PgScalar::Bool(*i != 0)),
            (PgScalar::Text(s), "bool") => match s.trim() {
                "true" | "t" | "1" => Ok(PgScalar::Bool(true)),
                "false" | "f" | "0" => Ok(PgScalar::Bool(false)),
                _ => Err(format!("cannot cast `{s}` to `bool`")),
            },
            (PgScalar::Text(s), "bytea") => Ok(PgScalar::Bytea(s.as_bytes().to_vec())),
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
            (PgScalar::Bytea(b), "text") => String::from_utf8(b.clone())
                .map(PgScalar::Text)
                .map_err(|e| format!("cannot cast bytea to `text`: {e}")),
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
        if ty.is_maybe() {
            return Ok(Value::Unknown);
        }
        return Err(format!("null provided for non-null type `{ty}`"));
    }
    match ty {
        Type::Maybe(inner) => decode_value(module, inner, jv),
        Type::Unit => Ok(Value::Unit),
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
                EnumVariantKind::Unit => EnumPayload::Unit,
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
        "numeric" => Ok(PgScalar::Numeric(
            jv.as_str()
                .map(String::from)
                .unwrap_or_else(|| jv.to_string()),
        )),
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

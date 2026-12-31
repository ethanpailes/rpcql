use rpcql_core::{BinOp, HostRuntime, Literal, ScalarType, UnOp};
use std::cmp::Ordering;

/// Minimal scalar value type pairing with `rpcql_core::MockDialect`.
#[derive(Debug, Clone, PartialEq)]
pub enum MockScalar {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Opaque { ty: String, value: String },
}

/// Minimal `HostRuntime` pairing with `rpcql_core::MockDialect` for tests and prototyping.
#[derive(Debug, Default, Clone)]
pub struct MockRuntime;

impl HostRuntime for MockRuntime {
    type Scalar = MockScalar;

    fn from_literal(&self, lit: &Literal) -> Result<Self::Scalar, String> {
        match lit {
            Literal::Bool(b) => Ok(MockScalar::Bool(*b)),
            Literal::Int(i) => Ok(MockScalar::Int(*i)),
            Literal::Float(f) => Ok(MockScalar::Float(*f)),
            Literal::String(s) => Ok(MockScalar::Str(s.clone())),
            Literal::Unknown | Literal::Unit => Err("not a scalar literal".to_string()),
        }
    }

    fn as_bool(&self, val: &Self::Scalar) -> Option<bool> {
        match val {
            MockScalar::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_int(&self, val: &Self::Scalar) -> Option<i64> {
        match val {
            MockScalar::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn eval_unop(&self, op: UnOp, val: &Self::Scalar) -> Result<Self::Scalar, String> {
        match (op, val) {
            (UnOp::Neg, MockScalar::Int(i)) => i
                .checked_neg()
                .map(MockScalar::Int)
                .ok_or_else(|| "integer overflow".to_string()),
            (UnOp::Neg, MockScalar::Float(f)) => Ok(MockScalar::Float(-f)),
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
            (MockScalar::Int(a), MockScalar::Int(b)) => {
                let res = match op {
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
                Ok(MockScalar::Int(res))
            }
            (MockScalar::Float(a), MockScalar::Float(b)) => {
                let res = match op {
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
                    _ => return Err(format!("unsupported float op {op}")),
                };
                Ok(MockScalar::Float(res))
            }
            _ => Err(format!("unsupported binop {op} on {left:?} and {right:?}")),
        }
    }

    fn cmp_scalar(&self, left: &Self::Scalar, right: &Self::Scalar) -> Result<Ordering, String> {
        match (left, right) {
            (MockScalar::Bool(a), MockScalar::Bool(b)) => Ok(a.cmp(b)),
            (MockScalar::Int(a), MockScalar::Int(b)) => Ok(a.cmp(b)),
            (MockScalar::Str(a), MockScalar::Str(b)) => Ok(a.cmp(b)),
            (MockScalar::Float(a), MockScalar::Float(b)) => a
                .partial_cmp(b)
                .ok_or_else(|| "cannot compare NaN".to_string()),
            (
                MockScalar::Opaque { ty: t1, value: v1 },
                MockScalar::Opaque { ty: t2, value: v2 },
            ) if t1 == t2 && t1 == "timestamp" => Ok(v1.cmp(v2)),
            _ => Err(format!("cannot compare {left:?} and {right:?}")),
        }
    }

    fn eval_cast(&self, val: &Self::Scalar, to: &ScalarType) -> Result<Self::Scalar, String> {
        match (val, to.as_str()) {
            (MockScalar::Bool(b), "bool") => Ok(MockScalar::Bool(*b)),
            (MockScalar::Int(i), "int" | "int64") => Ok(MockScalar::Int(*i)),
            (MockScalar::Float(f), "float64") => Ok(MockScalar::Float(*f)),
            (MockScalar::Str(s), "string") => Ok(MockScalar::Str(s.clone())),
            (MockScalar::Int(i), "float64") => Ok(MockScalar::Float(*i as f64)),
            (MockScalar::Float(f), "int" | "int64") => Ok(MockScalar::Int(*f as i64)),
            (MockScalar::Bool(b), "string") => Ok(MockScalar::Str(b.to_string())),
            (MockScalar::Int(i), "string") => Ok(MockScalar::Str(i.to_string())),
            (MockScalar::Float(f), "string") => Ok(MockScalar::Str(f.to_string())),
            (MockScalar::Str(s), "int" | "int64") => s
                .trim()
                .parse::<i64>()
                .map(MockScalar::Int)
                .map_err(|e| format!("cannot cast `{s}` to `{to}`: {e}")),
            (MockScalar::Str(s), "float64") => s
                .trim()
                .parse::<f64>()
                .map(MockScalar::Float)
                .map_err(|e| format!("cannot cast `{s}` to `{to}`: {e}")),
            (MockScalar::Str(s), "bool") => match s.trim() {
                "true" | "1" => Ok(MockScalar::Bool(true)),
                "false" | "0" => Ok(MockScalar::Bool(false)),
                _ => Err(format!("cannot cast `{s}` to `bool`")),
            },
            (MockScalar::Str(s), other) => Ok(MockScalar::Opaque {
                ty: other.to_string(),
                value: s.clone(),
            }),
            (MockScalar::Opaque { value, .. }, "string") => Ok(MockScalar::Str(value.clone())),
            (MockScalar::Opaque { ty, value }, other) if ty == other => Ok(MockScalar::Opaque {
                ty: ty.clone(),
                value: value.clone(),
            }),
            _ => Err(format!("cannot cast {val:?} to `{to}`")),
        }
    }
}

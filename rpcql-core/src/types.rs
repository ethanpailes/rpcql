use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub struct $name(pub u32);
    };
}

id_type!(StructId);
id_type!(EnumId);
id_type!(FnId);
id_type!(QueryId);
id_type!(ModId);
id_type!(LocalId);
id_type!(RowId);
id_type!(RelId);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScalarType(pub String);

impl ScalarType {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn bool() -> Self {
        Self("bool".to_string())
    }

    pub fn int() -> Self {
        Self("int".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ScalarType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct RecordType {
    pub fields: BTreeMap<String, Type>,
}

impl RecordType {
    pub fn new(fields: BTreeMap<String, Type>) -> Self {
        Self { fields }
    }

    pub fn empty() -> Self {
        Self {
            fields: BTreeMap::new(),
        }
    }

    pub fn nullable(&self) -> Self {
        let fields = self
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), Type::maybe(v.clone())))
            .collect();
        Self { fields }
    }
}

/// Expected row cardinality of a staged relation query or `modify ... .returning(...)` result
/// when materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowCardinality {
    /// Zero or more rows (`rel R` or `mod rel R`).
    #[default]
    Many,
    /// Zero or one row (`.first()`, type `First<R>` or `mod First<R>`). Queries lower with
    /// `LIMIT 1`; `modify ... .returning(...)` enforces cardinality on returned rows without
    /// injecting `LIMIT`.
    Optional,
    /// Exactly one row (`.one()`, type `One<R>` or `mod One<R>`; errors on 0 or >1 rows).
    /// Queries lower with `LIMIT 2`; `modify ... .returning(...)` enforces cardinality on
    /// returned rows without injecting `LIMIT`.
    One,
}

impl RowCardinality {
    /// Returns `true` when this cardinality is [`RowCardinality::Many`].
    pub fn is_many(&self) -> bool {
        *self == Self::Many
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Type {
    Scalar(ScalarType),
    Maybe(Box<Type>),
    List(Box<Type>),
    Unit,
    Tuple(Vec<Type>),
    Struct {
        id: StructId,
        name: String,
        args: Vec<Type>,
    },
    Enum {
        id: EnumId,
        name: String,
        args: Vec<Type>,
    },
    Ptr(Box<Type>),
    Record(RecordType),
    Rel(Box<Type>),
    /// Staged 0-or-1 row query or returning-modification result (`.first()`).
    First(Box<Type>),
    /// Staged exactly-1 row query or returning-modification result (`.one()`).
    One(Box<Type>),
    Mod(Box<Type>),
    Fn {
        param: Box<Type>,
        ret: Box<Type>,
    },
    Callback {
        param: Box<Type>,
        ret: Box<Type>,
    },
    /// Generic type parameter scoped to a `fn`, `struct`, `enum`, or `query`.
    TypeParam {
        index: u32,
        name: String,
    },
}

impl Type {
    pub fn scalar(name: impl Into<String>) -> Self {
        Self::Scalar(ScalarType::new(name))
    }

    pub fn bool() -> Self {
        Self::Scalar(ScalarType::bool())
    }

    pub fn int() -> Self {
        Self::Scalar(ScalarType::int())
    }

    /// Flattens `Maybe<Maybe<T>>` into `Maybe<T>`.
    pub fn maybe(inner: Type) -> Self {
        match inner {
            Type::Maybe(_) => inner,
            other => Type::Maybe(Box::new(other)),
        }
    }

    pub fn list(inner: Type) -> Self {
        Type::List(Box::new(inner))
    }

    pub fn rel(row: Type) -> Self {
        Type::Rel(Box::new(row))
    }

    pub fn first(row: Type) -> Self {
        Type::First(Box::new(row))
    }

    pub fn one(row: Type) -> Self {
        Type::One(Box::new(row))
    }

    pub fn mod_ty(inner: Type) -> Self {
        Type::Mod(Box::new(inner))
    }

    /// Returns the row cardinality and row type for `rel R`, `First<R>`, or `One<R>`.
    pub fn row_cardinality_and_type(&self) -> Option<(RowCardinality, &Type)> {
        match self {
            Type::Rel(r) => Some((RowCardinality::Many, r)),
            Type::First(r) => Some((RowCardinality::Optional, r)),
            Type::One(r) => Some((RowCardinality::One, r)),
            _ => None,
        }
    }

    /// Returns the returning row cardinality and row type for `mod rel R`, `mod First<R>`, or
    /// `mod One<R>`.
    pub fn mod_return_row(&self) -> Option<(RowCardinality, &Type)> {
        match self {
            Type::Mod(inner) => inner.row_cardinality_and_type(),
            _ => None,
        }
    }

    pub fn is_maybe(&self) -> bool {
        matches!(self, Type::Maybe(_))
    }

    pub fn unwrap_maybe(&self) -> &Type {
        match self {
            Type::Maybe(inner) => inner,
            other => other,
        }
    }

    pub fn is_bool(&self) -> bool {
        matches!(self, Type::Scalar(s) if s.0 == "bool")
    }

    pub fn is_int(&self) -> bool {
        matches!(self, Type::Scalar(s) if s.0 == "int")
    }

    pub fn is_bool3(&self) -> bool {
        self.unwrap_maybe().is_bool()
    }

    /// True if this type may appear as a column in a record (`S` or `Maybe<S>`).
    pub fn is_column_type(&self) -> bool {
        matches!(self.unwrap_maybe(), Type::Scalar(_))
    }

    pub fn has_type_params(&self) -> bool {
        match self {
            Type::TypeParam { .. } => true,
            Type::Scalar(_) | Type::Unit => false,
            Type::Maybe(t)
            | Type::List(t)
            | Type::Rel(t)
            | Type::First(t)
            | Type::One(t)
            | Type::Mod(t)
            | Type::Ptr(t) => t.has_type_params(),
            Type::Tuple(ts) => ts.iter().any(Type::has_type_params),
            Type::Struct { args, .. } | Type::Enum { args, .. } => {
                args.iter().any(Type::has_type_params)
            }
            Type::Record(r) => r.fields.values().any(Type::has_type_params),
            Type::Fn { param, ret } | Type::Callback { param, ret } => {
                param.has_type_params() || ret.has_type_params()
            }
        }
    }

    pub fn substitute(&self, args: &[Type]) -> Type {
        match self {
            Type::TypeParam { index, .. } => args
                .get(*index as usize)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            Type::Scalar(_) | Type::Unit => self.clone(),
            Type::Maybe(t) => Type::maybe(t.substitute(args)),
            Type::List(t) => Type::list(t.substitute(args)),
            Type::Rel(t) => Type::rel(t.substitute(args)),
            Type::First(t) => Type::first(t.substitute(args)),
            Type::One(t) => Type::one(t.substitute(args)),
            Type::Mod(t) => Type::mod_ty(t.substitute(args)),
            Type::Ptr(t) => Type::Ptr(Box::new(t.substitute(args))),
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(|t| t.substitute(args)).collect()),
            Type::Struct {
                id,
                name,
                args: sargs,
            } => Type::Struct {
                id: *id,
                name: name.clone(),
                args: sargs.iter().map(|t| t.substitute(args)).collect(),
            },
            Type::Enum {
                id,
                name,
                args: eargs,
            } => Type::Enum {
                id: *id,
                name: name.clone(),
                args: eargs.iter().map(|t| t.substitute(args)).collect(),
            },
            Type::Record(r) => Type::Record(RecordType::new(
                r.fields
                    .iter()
                    .map(|(k, v)| (k.clone(), v.substitute(args)))
                    .collect(),
            )),
            Type::Fn { param, ret } => Type::Fn {
                param: Box::new(param.substitute(args)),
                ret: Box::new(ret.substitute(args)),
            },
            Type::Callback { param, ret } => Type::Callback {
                param: Box::new(param.substitute(args)),
                ret: Box::new(ret.substitute(args)),
            },
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Scalar(s) => write!(f, "{s}"),
            Type::Maybe(t) => write!(f, "Maybe<{t}>"),
            Type::List(t) => write!(f, "List<{t}>"),
            Type::Unit => write!(f, "()"),
            Type::Tuple(ts) => {
                write!(f, "(")?;
                for (i, t) in ts.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{t}")?;
                }
                if ts.len() == 1 {
                    write!(f, ",")?;
                }
                write!(f, ")")
            }
            Type::Struct { name, args, .. } | Type::Enum { name, args, .. } => {
                write!(f, "{name}")?;
                if !args.is_empty() {
                    write!(f, "<")?;
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{a}")?;
                    }
                    write!(f, ">")?;
                }
                Ok(())
            }
            Type::Record(r) => {
                write!(f, "{{")?;
                for (i, (k, v)) in r.fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Type::Rel(r) => write!(f, "rel {r}"),
            Type::First(r) => write!(f, "First<{r}>"),
            Type::One(r) => write!(f, "One<{r}>"),
            Type::Mod(t) => write!(f, "mod {t}"),
            Type::Ptr(t) => write!(f, "*{t}"),
            Type::Fn { param, ret } => write!(f, "fn({param}) -> {ret}"),
            Type::Callback { param, ret } => write!(f, "\\{param} -> {ret}"),
            Type::TypeParam { name, .. } => write!(f, "{name}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructFieldDef {
    pub name: String,
    pub ty: Type,
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructDef {
    pub id: StructId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    pub type_params: Vec<String>,
    pub fields: Vec<StructFieldDef>,
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnumVariantKind {
    Unit,
    Tuple(Vec<Type>),
    Struct(Vec<StructFieldDef>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumVariantDef {
    pub name: String,
    pub kind: EnumVariantKind,
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDef {
    pub id: EnumId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    pub type_params: Vec<String>,
    pub variants: Vec<EnumVariantDef>,
    pub doc: Option<String>,
}

use crate::catalog::Catalog;
use crate::ir::{ModPlan, ParamValue, RelGraph};
use crate::ops::{BinOp, Literal, UnOp};
use crate::types::{ScalarType, Type};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;

/// Compile-time SQL/relational feature flags declared by a [`Dialect`].
///
/// Defaults to `true` for all flags so existing dialects keep their behavior unless they
/// explicitly opt out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    /// Supports `.returning(...)` on `insert` / `update` / `delete`.
    pub returning: bool,
    /// Supports `.outer_join(...)` (`FULL OUTER JOIN`).
    pub full_outer_join: bool,
    /// Supports explicit conflict target columns in `.on_conflict(:col, ...)`.
    pub targeted_on_conflict: bool,
    /// Supports explicit `rows(...)` / `range(...)` frames alongside ranking/navigation window functions.
    pub framed_ranking_windows: bool,
    /// Supports `.lock_for_update(...)` and `.lock_for_share(...)` row-level locking clauses.
    pub row_locking: bool,
    /// Supports `nowait` / `skip_locked` contention modifiers on `.lock_for_share(...)`.
    pub row_lock_share_modifiers: bool,
    /// Supports `.lock_for_update(...)` / `.lock_for_share(...)` on outer joins
    /// (`left_join`, `right_join`, `outer_join`).
    pub row_lock_outer_join: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            returning: true,
            full_outer_join: true,
            targeted_on_conflict: true,
            framed_ranking_windows: true,
            row_locking: true,
            row_lock_share_modifiers: true,
            row_lock_outer_join: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FnSig {
    pub params: Vec<Type>,
    pub ret: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialectError(pub String);

impl fmt::Display for DialectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DialectError {}

/// Runtime shape of a bound parameter passed into `Dialect::lower_to_sql`
/// (allows dialects without native array params, such as SQLite, to expand `in` lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamShape {
    Scalar,
    List(usize),
}

impl ParamShape {
    pub fn from_value<S>(val: &ParamValue<S>) -> Self {
        match val {
            ParamValue::Scalar(_) | ParamValue::Unknown => ParamShape::Scalar,
            ParamValue::List(items) => ParamShape::List(items.len()),
        }
    }
}

/// Maps a positional SQL placeholder in `SqlQuery` back to `Vec<ParamValue<S>>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamBinding {
    Whole(usize),
    ListElem { param: usize, index: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlQuery {
    pub sql: String,
    pub param_bindings: Vec<ParamBinding>,
}

/// Compile-time, pure database dialect contract (no live DB connection required).
pub trait Dialect {
    fn name(&self) -> &str;

    /// Returns true if `name` is a recognized scalar type for this engine.
    fn is_scalar(&self, name: &str) -> bool;

    /// Compile-time feature capabilities supported by this engine.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// Returns all recognized scalar type names for this engine (for completions/introspection).
    fn scalar_types(&self) -> Vec<&str> {
        Vec::new()
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool;
    fn is_orderable(&self, ty: &ScalarType) -> bool;
    fn is_equatable(&self, ty: &ScalarType) -> bool;

    fn int_literal_type(&self) -> ScalarType {
        ScalarType::int()
    }

    fn float_literal_type(&self) -> ScalarType {
        ScalarType::new("float64")
    }

    fn string_literal_type(&self) -> ScalarType {
        ScalarType::new("string")
    }

    /// Returns true if `from` may be explicitly cast to `to` via `cast(expr, to)`.
    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        self.is_scalar(from.as_str()) && self.is_scalar(to.as_str())
    }

    /// Return type of `avg(e)` when `e` has numeric scalar type `ty` (before `Maybe` wrapping).
    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType>;

    /// Return type of a unary arithmetic/negation op on a non-`Maybe` scalar.
    fn unop_type(&self, op: UnOp, ty: &ScalarType) -> Option<ScalarType> {
        match op {
            UnOp::Neg if self.is_numeric(ty) => Some(ty.clone()),
            _ => None,
        }
    }

    /// Return type of a binary arithmetic op on non-`Maybe` scalars.
    fn binop_type(&self, op: BinOp, left: &ScalarType, right: &ScalarType) -> Option<ScalarType> {
        if op.is_arithmetic() && left == right && self.is_numeric(left) {
            Some(left.clone())
        } else {
            None
        }
    }

    /// Look up a host-engine scalar function callable inside `qexpr`.
    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig>;

    /// Returns all host-engine scalar function names callable inside `qexpr`.
    fn scalar_fn_names(&self) -> Vec<&str> {
        Vec::new()
    }

    /// Returns all host-engine scalar functions and their signatures.
    fn scalar_fns(&self) -> Vec<(&str, FnSig)> {
        self.scalar_fn_names()
            .into_iter()
            .filter_map(|name| self.scalar_fn_sig(name).map(|sig| (name, sig)))
            .collect()
    }

    /// Look up a custom host-engine aggregate function callable in aggregate contexts.
    fn agg_fn_sig(&self, _name: &str) -> Option<FnSig> {
        None
    }

    /// Parse backend DDL scripts into a `Catalog` offline.
    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError>;

    /// Lower a callback-free `RelGraph` into parameterized SQL for this dialect.
    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError>;

    /// Lower a callback-free `ModPlan` into parameterized SQL (`Ok(None)` for a dynamic
    /// zero-column `update`, an empty `InsertMany`, or [`ModPlanKind::Noop`](crate::ir::ModPlanKind::Noop),
    /// which should be treated as a no-op).
    fn lower_mod_to_sql(
        &self,
        _plan: &ModPlan,
        _param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        Err(DialectError(format!(
            "dialect `{}` does not support SQL lowering for modifications",
            self.name()
        )))
    }
}

/// Script-phase execution contract supplying host scalar values and operations.
pub trait HostRuntime {
    type Scalar: Clone + PartialEq + fmt::Debug;

    fn from_literal(&self, lit: &Literal) -> Result<Self::Scalar, String>;
    fn as_bool(&self, val: &Self::Scalar) -> Option<bool>;
    fn as_int(&self, val: &Self::Scalar) -> Option<i64>;
    fn eval_unop(&self, op: UnOp, val: &Self::Scalar) -> Result<Self::Scalar, String>;
    fn eval_binop(
        &self,
        op: BinOp,
        left: &Self::Scalar,
        right: &Self::Scalar,
    ) -> Result<Self::Scalar, String>;
    fn cmp_scalar(&self, left: &Self::Scalar, right: &Self::Scalar) -> Result<Ordering, String>;

    /// Evaluates an explicit script-phase `cast(val, to)` between dialect scalar types.
    fn eval_cast(&self, _val: &Self::Scalar, to: &ScalarType) -> Result<Self::Scalar, String> {
        Err(format!("runtime does not support casting to `{to}`"))
    }
}

/// Minimal in-memory dialect used for compiler unit tests and examples.
#[derive(Debug, Default, Clone)]
pub struct MockDialect;

impl Dialect for MockDialect {
    fn name(&self) -> &str {
        "mock"
    }

    fn is_scalar(&self, name: &str) -> bool {
        self.scalar_types().contains(&name)
    }

    fn scalar_types(&self) -> Vec<&str> {
        vec![
            "bool",
            "int",
            "int64",
            "float64",
            "string",
            "timestamp",
            "uuid",
            "json",
        ]
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool {
        matches!(ty.as_str(), "int" | "int64" | "float64")
    }

    fn is_orderable(&self, ty: &ScalarType) -> bool {
        matches!(
            ty.as_str(),
            "bool" | "int" | "int64" | "float64" | "string" | "timestamp"
        )
    }

    fn is_equatable(&self, ty: &ScalarType) -> bool {
        self.is_scalar(ty.as_str()) && ty.as_str() != "json"
    }

    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        if self.is_numeric(ty) {
            Some(ScalarType::new("float64"))
        } else {
            None
        }
    }

    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        match name {
            "lower" | "upper" | "trim" => Some(FnSig {
                params: vec![Type::scalar("string")],
                ret: Type::scalar("string"),
            }),
            "like" => Some(FnSig {
                params: vec![Type::scalar("string"), Type::scalar("string")],
                ret: Type::bool(),
            }),
            "abs" => Some(FnSig {
                params: vec![Type::int()],
                ret: Type::int(),
            }),
            "now" => Some(FnSig {
                params: vec![],
                ret: Type::scalar("timestamp"),
            }),
            _ => None,
        }
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        vec!["lower", "upper", "trim", "like", "abs", "now"]
    }

    fn load_schema_ddl(&self, _ddl: &str) -> Result<Catalog, DialectError> {
        Err(DialectError(
            "MockDialect does not support DDL loading; pass a Catalog directly".to_string(),
        ))
    }

    fn lower_to_sql(
        &self,
        _graph: &RelGraph,
        _param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        Err(DialectError(
            "MockDialect does not support SQL lowering".to_string(),
        ))
    }
}

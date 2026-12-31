use rpcql_core::{
    BuiltinFn, EnumId, ExprIr, FnId, LocalId, ModPlan, PatternIr, QueryParamIr, RelId,
    RowCardinality, RowLock, ScalarIr, StructId,
};
use std::collections::{BTreeMap, HashMap};

/// Index of a cell inside an interpreter invocation's pointer arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellId(pub usize);

/// Non-null safe pointer pointing to an arena cell (or an interior struct field of it).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Ptr {
    pub cell: CellId,
    pub path: Vec<String>,
}

/// Runtime value in the script phase. All values have value semantics (no aliasing),
/// except `Value::Ptr` which provides explicit non-null shared pointer references.
/// `Maybe<T>` is represented flat: `Value::Unknown` for `unknown`, and the inner value directly otherwise.
#[derive(Debug, Clone, PartialEq)]
pub enum Value<S> {
    Scalar(S),
    Unknown,
    Unit,
    Tuple(Vec<Value<S>>),
    List(Vec<Value<S>>),
    Struct {
        struct_id: StructId,
        fields: BTreeMap<String, Value<S>>,
    },
    /// Anonymous record value (produced by materialized queries and `{ k: v }` in `test` blocks).
    Record(BTreeMap<String, Value<S>>),
    Enum {
        enum_id: EnumId,
        variant: String,
        payload: EnumPayload<S>,
    },
    Ptr(Ptr),
    Rel(RelId),
    /// Staged single-row query (`r.first()` or `r.one()`).
    Row {
        rel: RelId,
        cardinality: RowCardinality,
    },
    /// Terminal locked query (`r.lock_for_update(...)` / `r.first().lock_for_update(...)`).
    Locked {
        rel: RelId,
        cardinality: RowCardinality,
        lock: RowLock,
    },
    Mod(Box<ModPlan>),
    Fn(FnId),
    Builtin(BuiltinFn),
    EnumTupleCtor {
        enum_id: EnumId,
        variant: String,
    },
    Closure(Closure<S>),
    /// An already-instantiated, callback-free query callback whose script captures
    /// have been lowered to `Param(usize)` indices and whose nested callback calls
    /// have been beta-reduced.
    Callback(CallbackValue),
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnumPayload<S> {
    Unit,
    Tuple(Vec<Value<S>>),
    Struct(BTreeMap<String, Value<S>>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Closure<S> {
    pub param: PatternIr,
    pub body: Box<ExprIr>,
    pub env: HashMap<LocalId, Value<S>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallbackValue {
    pub param: QueryParamIr,
    pub body: ScalarIr,
}

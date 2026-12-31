use rpcql_core::{
    BuiltinFn, EnumId, ExprIr, FnId, LocalId, ModPlan, PatternIr, QueryParamIr, RelId,
    RowCardinality, RowLock, ScalarIr, StructId,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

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
#[derive(Debug)]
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
    Closure(Box<Closure<S>>),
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
    pub escaped: Arc<HashSet<LocalId>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallbackValue {
    pub param: QueryParamIr,
    pub body: ScalarIr,
}

fn take_children<S>(val: &mut Value<S>, stack: &mut Vec<Value<S>>) {
    match val {
        Value::Tuple(items) | Value::List(items) => {
            stack.append(items);
        }
        Value::Struct { fields, .. } | Value::Record(fields) => {
            for (_, v) in std::mem::take(fields) {
                stack.push(v);
            }
        }
        Value::Enum { payload, .. } => match std::mem::replace(payload, EnumPayload::Unit) {
            EnumPayload::Unit => {}
            EnumPayload::Tuple(mut items) => stack.append(&mut items),
            EnumPayload::Struct(fields) => {
                for (_, v) in fields {
                    stack.push(v);
                }
            }
        },
        Value::Closure(cl) => {
            for (_, v) in cl.env.drain() {
                stack.push(v);
            }
        }
        Value::Scalar(_)
        | Value::Unknown
        | Value::Unit
        | Value::Ptr(_)
        | Value::Rel(_)
        | Value::Row { .. }
        | Value::Locked { .. }
        | Value::Mod(_)
        | Value::Fn(_)
        | Value::Builtin(_)
        | Value::EnumTupleCtor { .. }
        | Value::Callback(_) => {}
    }
}

/// Drops a potentially deeply nested [`Value`] without recursing on the call stack.
pub fn drop_value<S>(mut val: Value<S>) {
    let mut stack = Vec::new();
    take_children(&mut val, &mut stack);
    drop(val);
    while let Some(mut v) = stack.pop() {
        take_children(&mut v, &mut stack);
    }
}

enum CloneTask<'a, S> {
    Visit(&'a Value<S>),
    BuildTuple(usize),
    BuildList(usize),
    BuildStruct(StructId, Vec<String>),
    BuildRecord(Vec<String>),
    BuildEnumTuple(EnumId, String, usize),
    BuildEnumStruct(EnumId, String, Vec<String>),
    BuildClosure {
        param: PatternIr,
        body: Box<ExprIr>,
        keys: Vec<LocalId>,
        escaped: Arc<HashSet<LocalId>>,
    },
}

impl<S: Clone> Clone for Value<S> {
    fn clone(&self) -> Self {
        let mut tasks = vec![CloneTask::Visit(self)];
        let mut out: Vec<Value<S>> = Vec::new();
        while let Some(task) = tasks.pop() {
            match task {
                CloneTask::Visit(v) => match v {
                    Value::Scalar(s) => out.push(Value::Scalar(s.clone())),
                    Value::Unknown => out.push(Value::Unknown),
                    Value::Unit => out.push(Value::Unit),
                    Value::Ptr(p) => out.push(Value::Ptr(p.clone())),
                    Value::Rel(r) => out.push(Value::Rel(*r)),
                    Value::Row { rel, cardinality } => out.push(Value::Row {
                        rel: *rel,
                        cardinality: *cardinality,
                    }),
                    Value::Locked {
                        rel,
                        cardinality,
                        lock,
                    } => out.push(Value::Locked {
                        rel: *rel,
                        cardinality: *cardinality,
                        lock: *lock,
                    }),
                    Value::Mod(m) => out.push(Value::Mod(m.clone())),
                    Value::Fn(f) => out.push(Value::Fn(*f)),
                    Value::Builtin(b) => out.push(Value::Builtin(b.clone())),
                    Value::EnumTupleCtor { enum_id, variant } => out.push(Value::EnumTupleCtor {
                        enum_id: *enum_id,
                        variant: variant.clone(),
                    }),
                    Value::Callback(cb) => out.push(Value::Callback(cb.clone())),
                    Value::Tuple(items) => {
                        tasks.push(CloneTask::BuildTuple(items.len()));
                        for item in items.iter().rev() {
                            tasks.push(CloneTask::Visit(item));
                        }
                    }
                    Value::List(items) => {
                        tasks.push(CloneTask::BuildList(items.len()));
                        for item in items.iter().rev() {
                            tasks.push(CloneTask::Visit(item));
                        }
                    }
                    Value::Struct { struct_id, fields } => {
                        let keys: Vec<String> = fields.keys().cloned().collect();
                        tasks.push(CloneTask::BuildStruct(*struct_id, keys));
                        for val in fields.values().rev() {
                            tasks.push(CloneTask::Visit(val));
                        }
                    }
                    Value::Record(fields) => {
                        let keys: Vec<String> = fields.keys().cloned().collect();
                        tasks.push(CloneTask::BuildRecord(keys));
                        for val in fields.values().rev() {
                            tasks.push(CloneTask::Visit(val));
                        }
                    }
                    Value::Enum {
                        enum_id,
                        variant,
                        payload,
                    } => match payload {
                        EnumPayload::Unit => out.push(Value::Enum {
                            enum_id: *enum_id,
                            variant: variant.clone(),
                            payload: EnumPayload::Unit,
                        }),
                        EnumPayload::Tuple(items) => {
                            tasks.push(CloneTask::BuildEnumTuple(
                                *enum_id,
                                variant.clone(),
                                items.len(),
                            ));
                            for item in items.iter().rev() {
                                tasks.push(CloneTask::Visit(item));
                            }
                        }
                        EnumPayload::Struct(fields) => {
                            let keys: Vec<String> = fields.keys().cloned().collect();
                            tasks.push(CloneTask::BuildEnumStruct(
                                *enum_id,
                                variant.clone(),
                                keys,
                            ));
                            for val in fields.values().rev() {
                                tasks.push(CloneTask::Visit(val));
                            }
                        }
                    },
                    Value::Closure(cl) => {
                        let mut keys = Vec::with_capacity(cl.env.len());
                        let mut vals = Vec::with_capacity(cl.env.len());
                        for (k, val) in &cl.env {
                            keys.push(*k);
                            vals.push(val);
                        }
                        tasks.push(CloneTask::BuildClosure {
                            param: cl.param.clone(),
                            body: cl.body.clone(),
                            keys,
                            escaped: cl.escaped.clone(),
                        });
                        for val in vals.into_iter().rev() {
                            tasks.push(CloneTask::Visit(val));
                        }
                    }
                },
                CloneTask::BuildTuple(n) => {
                    let start = out.len() - n;
                    let items = out.split_off(start);
                    out.push(Value::Tuple(items));
                }
                CloneTask::BuildList(n) => {
                    let start = out.len() - n;
                    let items = out.split_off(start);
                    out.push(Value::List(items));
                }
                CloneTask::BuildStruct(struct_id, keys) => {
                    let start = out.len() - keys.len();
                    let vals = out.split_off(start);
                    out.push(Value::Struct {
                        struct_id,
                        fields: keys.into_iter().zip(vals).collect(),
                    });
                }
                CloneTask::BuildRecord(keys) => {
                    let start = out.len() - keys.len();
                    let vals = out.split_off(start);
                    out.push(Value::Record(keys.into_iter().zip(vals).collect()));
                }
                CloneTask::BuildEnumTuple(enum_id, variant, n) => {
                    let start = out.len() - n;
                    let items = out.split_off(start);
                    out.push(Value::Enum {
                        enum_id,
                        variant,
                        payload: EnumPayload::Tuple(items),
                    });
                }
                CloneTask::BuildEnumStruct(enum_id, variant, keys) => {
                    let start = out.len() - keys.len();
                    let vals = out.split_off(start);
                    out.push(Value::Enum {
                        enum_id,
                        variant,
                        payload: EnumPayload::Struct(keys.into_iter().zip(vals).collect()),
                    });
                }
                CloneTask::BuildClosure {
                    param,
                    body,
                    keys,
                    escaped,
                } => {
                    let start = out.len() - keys.len();
                    let vals = out.split_off(start);
                    out.push(Value::Closure(Box::new(Closure {
                        param,
                        body,
                        env: keys.into_iter().zip(vals).collect(),
                        escaped,
                    })));
                }
            }
        }
        out.pop().expect("clone must produce one value")
    }
}

impl<S: PartialEq> PartialEq for Value<S> {
    fn eq(&self, other: &Self) -> bool {
        let mut stack = vec![(self, other)];
        while let Some((a, b)) = stack.pop() {
            match (a, b) {
                (Value::Scalar(x), Value::Scalar(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (Value::Unknown, Value::Unknown) | (Value::Unit, Value::Unit) => {}
                (Value::Ptr(x), Value::Ptr(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (Value::Rel(x), Value::Rel(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (
                    Value::Row {
                        rel: r1,
                        cardinality: c1,
                    },
                    Value::Row {
                        rel: r2,
                        cardinality: c2,
                    },
                ) => {
                    if r1 != r2 || c1 != c2 {
                        return false;
                    }
                }
                (
                    Value::Locked {
                        rel: r1,
                        cardinality: c1,
                        lock: l1,
                    },
                    Value::Locked {
                        rel: r2,
                        cardinality: c2,
                        lock: l2,
                    },
                ) => {
                    if r1 != r2 || c1 != c2 || l1 != l2 {
                        return false;
                    }
                }
                (Value::Mod(x), Value::Mod(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (Value::Fn(x), Value::Fn(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (Value::Builtin(x), Value::Builtin(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (
                    Value::EnumTupleCtor {
                        enum_id: e1,
                        variant: v1,
                    },
                    Value::EnumTupleCtor {
                        enum_id: e2,
                        variant: v2,
                    },
                ) => {
                    if e1 != e2 || v1 != v2 {
                        return false;
                    }
                }
                (Value::Callback(x), Value::Callback(y)) => {
                    if x != y {
                        return false;
                    }
                }
                (Value::Tuple(xs), Value::Tuple(ys)) | (Value::List(xs), Value::List(ys)) => {
                    if xs.len() != ys.len() {
                        return false;
                    }
                    for (x, y) in xs.iter().zip(ys.iter()) {
                        stack.push((x, y));
                    }
                }
                (
                    Value::Struct {
                        struct_id: s1,
                        fields: f1,
                    },
                    Value::Struct {
                        struct_id: s2,
                        fields: f2,
                    },
                ) => {
                    if s1 != s2 || f1.len() != f2.len() {
                        return false;
                    }
                    for ((k1, v1), (k2, v2)) in f1.iter().zip(f2.iter()) {
                        if k1 != k2 {
                            return false;
                        }
                        stack.push((v1, v2));
                    }
                }
                (Value::Record(f1), Value::Record(f2)) => {
                    if f1.len() != f2.len() {
                        return false;
                    }
                    for ((k1, v1), (k2, v2)) in f1.iter().zip(f2.iter()) {
                        if k1 != k2 {
                            return false;
                        }
                        stack.push((v1, v2));
                    }
                }
                (
                    Value::Enum {
                        enum_id: e1,
                        variant: v1,
                        payload: p1,
                    },
                    Value::Enum {
                        enum_id: e2,
                        variant: v2,
                        payload: p2,
                    },
                ) => {
                    if e1 != e2 || v1 != v2 {
                        return false;
                    }
                    match (p1, p2) {
                        (EnumPayload::Unit, EnumPayload::Unit) => {}
                        (EnumPayload::Tuple(xs), EnumPayload::Tuple(ys)) => {
                            if xs.len() != ys.len() {
                                return false;
                            }
                            for (x, y) in xs.iter().zip(ys.iter()) {
                                stack.push((x, y));
                            }
                        }
                        (EnumPayload::Struct(f1), EnumPayload::Struct(f2)) => {
                            if f1.len() != f2.len() {
                                return false;
                            }
                            for ((k1, v1), (k2, v2)) in f1.iter().zip(f2.iter()) {
                                if k1 != k2 {
                                    return false;
                                }
                                stack.push((v1, v2));
                            }
                        }
                        _ => return false,
                    }
                }
                (Value::Closure(c1), Value::Closure(c2)) => {
                    if c1.param != c2.param
                        || c1.body != c2.body
                        || c1.escaped != c2.escaped
                        || c1.env.len() != c2.env.len()
                    {
                        return false;
                    }
                    for (k, v1) in &c1.env {
                        let Some(v2) = c2.env.get(k) else {
                            return false;
                        };
                        stack.push((v1, v2));
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

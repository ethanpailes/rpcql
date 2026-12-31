use rpcql_core::{EnumId, RecordType, ScalarType, StructId, Type};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfType {
    Var(u32),
    Error,
    Scalar(ScalarType),
    Maybe(Box<InfType>),
    List(Box<InfType>),
    Unit,
    Tuple(Vec<InfType>),
    Struct {
        id: StructId,
        name: String,
        args: Vec<InfType>,
    },
    Enum {
        id: EnumId,
        name: String,
        args: Vec<InfType>,
    },
    Record(BTreeMap<String, InfType>),
    Rel(Box<InfType>),
    First(Box<InfType>),
    One(Box<InfType>),
    Mod(Box<InfType>),
    /// Nominal `Struct` or `Enum` whose query-typed fields (`rel`, `First`, `One`, `mod`) have
    /// been materialized to `List` / `Maybe` / record values after executing an entry point in a
    /// `suite` test.
    Materialized(Box<InfType>),
    Ptr(Box<InfType>),
    Fn {
        param: Box<InfType>,
        ret: Box<InfType>,
    },
    Callback {
        param: Box<InfType>,
        ret: Box<InfType>,
    },
    TypeParam {
        index: u32,
        name: String,
    },
}

impl InfType {
    pub fn bool() -> Self {
        InfType::Scalar(ScalarType::bool())
    }

    pub fn int() -> Self {
        InfType::Scalar(ScalarType::int())
    }

    pub fn scalar(name: impl Into<String>) -> Self {
        InfType::Scalar(ScalarType::new(name))
    }

    /// Flattens `Maybe<Maybe<T>>` into `Maybe<T>`.
    pub fn maybe(inner: InfType) -> Self {
        match inner {
            InfType::Maybe(_) | InfType::Error => inner,
            other => InfType::Maybe(Box::new(other)),
        }
    }

    pub fn list(inner: InfType) -> Self {
        InfType::List(Box::new(inner))
    }

    pub fn rel(inner: InfType) -> Self {
        InfType::Rel(Box::new(inner))
    }

    pub fn first(inner: InfType) -> Self {
        InfType::First(Box::new(inner))
    }

    pub fn one(inner: InfType) -> Self {
        InfType::One(Box::new(inner))
    }

    pub fn mod_ty(inner: InfType) -> Self {
        InfType::Mod(Box::new(inner))
    }

    pub fn materialized(inner: InfType) -> Self {
        match inner {
            InfType::Materialized(_) | InfType::Error => inner,
            other => InfType::Materialized(Box::new(other)),
        }
    }

    pub fn from_core(ty: &Type) -> Self {
        match ty {
            Type::Scalar(s) => InfType::Scalar(s.clone()),
            Type::Maybe(t) => InfType::maybe(Self::from_core(t)),
            Type::List(t) => InfType::list(Self::from_core(t)),
            Type::Unit => InfType::Unit,
            Type::Tuple(ts) => InfType::Tuple(ts.iter().map(Self::from_core).collect()),
            Type::Struct { id, name, args } => InfType::Struct {
                id: *id,
                name: name.clone(),
                args: args.iter().map(Self::from_core).collect(),
            },
            Type::Enum { id, name, args } => InfType::Enum {
                id: *id,
                name: name.clone(),
                args: args.iter().map(Self::from_core).collect(),
            },
            Type::Record(r) => InfType::Record(
                r.fields
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::from_core(v)))
                    .collect(),
            ),
            Type::Rel(r) => InfType::rel(Self::from_core(r)),
            Type::First(r) => InfType::first(Self::from_core(r)),
            Type::One(r) => InfType::one(Self::from_core(r)),
            Type::Mod(t) => InfType::mod_ty(Self::from_core(t)),
            Type::Ptr(t) => InfType::Ptr(Box::new(Self::from_core(t))),
            Type::Fn { param, ret } => InfType::Fn {
                param: Box::new(Self::from_core(param)),
                ret: Box::new(Self::from_core(ret)),
            },
            Type::Callback { param, ret } => InfType::Callback {
                param: Box::new(Self::from_core(param)),
                ret: Box::new(Self::from_core(ret)),
            },
            Type::TypeParam { index, name } => InfType::TypeParam {
                index: *index,
                name: name.clone(),
            },
        }
    }

    pub fn substitute_params(&self, args: &[InfType]) -> InfType {
        match self {
            InfType::TypeParam { index, .. } => args
                .get(*index as usize)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            InfType::Var(_) | InfType::Error | InfType::Scalar(_) | InfType::Unit => self.clone(),
            InfType::Maybe(t) => InfType::maybe(t.substitute_params(args)),
            InfType::List(t) => InfType::list(t.substitute_params(args)),
            InfType::Rel(t) => InfType::rel(t.substitute_params(args)),
            InfType::First(t) => InfType::first(t.substitute_params(args)),
            InfType::One(t) => InfType::one(t.substitute_params(args)),
            InfType::Mod(t) => InfType::mod_ty(t.substitute_params(args)),
            InfType::Materialized(t) => InfType::materialized(t.substitute_params(args)),
            InfType::Ptr(t) => InfType::Ptr(Box::new(t.substitute_params(args))),
            InfType::Tuple(ts) => {
                InfType::Tuple(ts.iter().map(|t| t.substitute_params(args)).collect())
            }
            InfType::Struct {
                id,
                name,
                args: sargs,
            } => InfType::Struct {
                id: *id,
                name: name.clone(),
                args: sargs.iter().map(|t| t.substitute_params(args)).collect(),
            },
            InfType::Enum {
                id,
                name,
                args: eargs,
            } => InfType::Enum {
                id: *id,
                name: name.clone(),
                args: eargs.iter().map(|t| t.substitute_params(args)).collect(),
            },
            InfType::Record(r) => InfType::Record(
                r.iter()
                    .map(|(k, v)| (k.clone(), v.substitute_params(args)))
                    .collect(),
            ),
            InfType::Fn { param, ret } => InfType::Fn {
                param: Box::new(param.substitute_params(args)),
                ret: Box::new(ret.substitute_params(args)),
            },
            InfType::Callback { param, ret } => InfType::Callback {
                param: Box::new(param.substitute_params(args)),
                ret: Box::new(ret.substitute_params(args)),
            },
        }
    }
}

#[derive(Default)]
pub struct TypeCtx {
    next_var: u32,
    bindings: HashMap<u32, InfType>,
}

impl TypeCtx {
    pub fn fresh_var(&mut self) -> InfType {
        let id = self.next_var;
        self.next_var += 1;
        InfType::Var(id)
    }

    pub fn resolve(&mut self, ty: &InfType) -> InfType {
        match ty {
            InfType::Var(id) => {
                if let Some(bound) = self.bindings.get(id).cloned() {
                    let res = self.resolve(&bound);
                    self.bindings.insert(*id, res.clone());
                    res
                } else {
                    InfType::Var(*id)
                }
            }
            InfType::Maybe(inner) => {
                let inner = self.resolve(inner);
                InfType::maybe(inner)
            }
            other => other.clone(),
        }
    }

    pub fn deep_resolve(&mut self, ty: &InfType) -> InfType {
        let ty = self.resolve(ty);
        match ty {
            InfType::Maybe(t) => InfType::maybe(self.deep_resolve(&t)),
            InfType::List(t) => InfType::list(self.deep_resolve(&t)),
            InfType::Rel(t) => InfType::rel(self.deep_resolve(&t)),
            InfType::First(t) => InfType::first(self.deep_resolve(&t)),
            InfType::One(t) => InfType::one(self.deep_resolve(&t)),
            InfType::Mod(t) => InfType::mod_ty(self.deep_resolve(&t)),
            InfType::Materialized(t) => InfType::materialized(self.deep_resolve(&t)),
            InfType::Ptr(t) => InfType::Ptr(Box::new(self.deep_resolve(&t))),
            InfType::Tuple(ts) => {
                InfType::Tuple(ts.iter().map(|t| self.deep_resolve(t)).collect())
            }
            InfType::Struct { id, name, args } => InfType::Struct {
                id,
                name,
                args: args.iter().map(|t| self.deep_resolve(t)).collect(),
            },
            InfType::Enum { id, name, args } => InfType::Enum {
                id,
                name,
                args: args.iter().map(|t| self.deep_resolve(t)).collect(),
            },
            InfType::Record(r) => InfType::Record(
                r.iter()
                    .map(|(k, v)| (k.clone(), self.deep_resolve(v)))
                    .collect(),
            ),
            InfType::Fn { param, ret } => InfType::Fn {
                param: Box::new(self.deep_resolve(&param)),
                ret: Box::new(self.deep_resolve(&ret)),
            },
            InfType::Callback { param, ret } => InfType::Callback {
                param: Box::new(self.deep_resolve(&param)),
                ret: Box::new(self.deep_resolve(&ret)),
            },
            other => other,
        }
    }

    fn occurs(&mut self, var: u32, ty: &InfType) -> bool {
        let ty = self.resolve(ty);
        match ty {
            InfType::Var(id) => id == var,
            InfType::Maybe(t)
            | InfType::List(t)
            | InfType::Rel(t)
            | InfType::First(t)
            | InfType::One(t)
            | InfType::Mod(t)
            | InfType::Materialized(t)
            | InfType::Ptr(t) => self.occurs(var, &t),
            InfType::Tuple(ts) => ts.iter().any(|t| self.occurs(var, t)),
            InfType::Struct { args, .. } | InfType::Enum { args, .. } => {
                args.iter().any(|t| self.occurs(var, t))
            }
            InfType::Record(r) => r.values().any(|t| self.occurs(var, t)),
            InfType::Fn { param, ret } | InfType::Callback { param, ret } => {
                self.occurs(var, &param) || self.occurs(var, &ret)
            }
            _ => false,
        }
    }

    /// Strict unification (no implicit widening).
    pub fn unify(&mut self, a: &InfType, b: &InfType) -> Result<(), String> {
        let a = self.resolve(a);
        let b = self.resolve(b);
        match (a, b) {
            (InfType::Error, _) | (_, InfType::Error) => Ok(()),
            (InfType::Var(x), InfType::Var(y)) if x == y => Ok(()),
            (InfType::Var(x), t) => {
                if self.occurs(x, &t) {
                    return Err(format!("infinite type detected involving {}", self.fmt(&t)));
                }
                self.bindings.insert(x, t);
                Ok(())
            }
            (t, InfType::Var(x)) => {
                if self.occurs(x, &t) {
                    return Err(format!("infinite type detected involving {}", self.fmt(&t)));
                }
                self.bindings.insert(x, t);
                Ok(())
            }
            (InfType::Scalar(x), InfType::Scalar(y)) if x == y => Ok(()),
            (InfType::Unit, InfType::Unit) => Ok(()),
            (InfType::Maybe(x), InfType::Maybe(y)) => self.unify(&x, &y),
            (InfType::List(x), InfType::List(y)) => self.unify(&x, &y),
            (InfType::Rel(x), InfType::Rel(y)) => self.unify(&x, &y),
            (InfType::First(x), InfType::First(y)) => self.unify(&x, &y),
            (InfType::One(x), InfType::One(y)) => self.unify(&x, &y),
            (InfType::Mod(x), InfType::Mod(y)) => self.unify(&x, &y),
            (InfType::Materialized(x), InfType::Materialized(y)) => self.unify(&x, &y),
            (InfType::Ptr(x), InfType::Ptr(y)) => self.unify(&x, &y),
            (InfType::Tuple(xs), InfType::Tuple(ys)) if xs.len() == ys.len() => {
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (
                InfType::Struct {
                    id: id1,
                    args: a1,
                    ..
                },
                InfType::Struct {
                    id: id2,
                    args: a2,
                    ..
                },
            ) if id1 == id2 && a1.len() == a2.len() => {
                for (x, y) in a1.iter().zip(a2.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (
                InfType::Enum {
                    id: id1,
                    args: a1,
                    ..
                },
                InfType::Enum {
                    id: id2,
                    args: a2,
                    ..
                },
            ) if id1 == id2 && a1.len() == a2.len() => {
                for (x, y) in a1.iter().zip(a2.iter()) {
                    self.unify(x, y)?;
                }
                Ok(())
            }
            (InfType::Record(r1), InfType::Record(r2)) if r1.len() == r2.len() => {
                for (k, v1) in &r1 {
                    let Some(v2) = r2.get(k) else {
                        return Err(format!(
                            "record field mismatch: missing field `{k}` in {}",
                            self.fmt(&InfType::Record(r2))
                        ));
                    };
                    self.unify(v1, v2)?;
                }
                Ok(())
            }
            (
                InfType::Fn {
                    param: p1,
                    ret: r1,
                },
                InfType::Fn {
                    param: p2,
                    ret: r2,
                },
            ) => {
                self.unify(&p1, &p2)?;
                self.unify(&r1, &r2)
            }
            (
                InfType::Callback {
                    param: p1,
                    ret: r1,
                },
                InfType::Callback {
                    param: p2,
                    ret: r2,
                },
            ) => {
                self.unify(&p1, &p2)?;
                self.unify(&r1, &r2)
            }
            (InfType::TypeParam { index: i1, .. }, InfType::TypeParam { index: i2, .. })
                if i1 == i2 =>
            {
                Ok(())
            }
            (a, b) => Err(format!(
                "type mismatch: expected `{}`, found `{}`",
                self.fmt(&b),
                self.fmt(&a)
            )),
        }
    }

    /// Checks that `actual` is assignable to `expected`, allowing implicit widening `T -> Maybe<T>`.
    pub fn coerce(&mut self, actual: &InfType, expected: &InfType) -> Result<(), String> {
        let a = self.resolve(actual);
        let e = self.resolve(expected);
        match (&a, &e) {
            (InfType::Error, _) | (_, InfType::Error) => Ok(()),
            // Allow `T -> Maybe<T>` when `a` is not itself `Maybe` or an unbound var.
            (InfType::Maybe(_), InfType::Maybe(_)) => self.unify(&a, &e),
            (InfType::Var(_), InfType::Maybe(_)) => self.unify(&a, &e),
            (_, InfType::Maybe(e_inner)) => {
                // First try unifying `a` with `e_inner` (widening T -> Maybe<T>).
                self.coerce(&a, e_inner).map_err(|_| {
                    format!(
                        "type mismatch: expected `{}`, found `{}`",
                        self.fmt(&e),
                        self.fmt(&a)
                    )
                })
            }
            (InfType::Tuple(as_), InfType::Tuple(es)) if as_.len() == es.len() => {
                for (a_elem, e_elem) in as_.iter().zip(es.iter()) {
                    self.coerce(a_elem, e_elem)?;
                }
                Ok(())
            }
            (InfType::List(al), InfType::List(el)) => {
                let al_r = self.resolve(al);
                let el_r = self.resolve(el);
                if matches!(al_r, InfType::Var(_)) {
                    self.unify(&al_r, &el_r)
                } else {
                    self.coerce(&al_r, &el_r)
                }
            }
            _ => self.unify(&a, &e),
        }
    }

    /// Unifies two sibling branch types (e.g. `if`/`else` or `match` arms), widening `T` + `Maybe<T>` to `Maybe<T>`.
    pub fn unify_branches(&mut self, a: &InfType, b: &InfType) -> Result<InfType, String> {
        let a = self.resolve(a);
        let b = self.resolve(b);
        match (&a, &b) {
            (InfType::Error, _) | (_, InfType::Error) => Ok(InfType::Error),
            (InfType::Maybe(ai), InfType::Maybe(bi)) => {
                let inner = self.unify_branches(ai, bi)?;
                Ok(InfType::maybe(inner))
            }
            (InfType::Maybe(ai), other) if !matches!(other, InfType::Var(_)) => {
                self.coerce(other, ai).map_err(|_| {
                    format!(
                        "incompatible branch types: `{}` and `{}`",
                        self.fmt(&a),
                        self.fmt(&b)
                    )
                })?;
                Ok(self.resolve(&a))
            }
            (other, InfType::Maybe(bi)) if !matches!(other, InfType::Var(_)) => {
                self.coerce(other, bi).map_err(|_| {
                    format!(
                        "incompatible branch types: `{}` and `{}`",
                        self.fmt(&a),
                        self.fmt(&b)
                    )
                })?;
                Ok(self.resolve(&b))
            }
            _ => {
                self.unify(&a, &b)?;
                Ok(self.resolve(&a))
            }
        }
    }

    pub fn to_core(&mut self, ty: &InfType) -> Result<Type, String> {
        let ty = self.deep_resolve(ty);
        self.to_core_inner(&ty)
    }

    fn to_core_inner(&self, ty: &InfType) -> Result<Type, String> {
        match ty {
            InfType::Var(_) => Err("cannot infer type; add an explicit type annotation".to_string()),
            InfType::Error => Ok(Type::Unit),
            InfType::Scalar(s) => Ok(Type::Scalar(s.clone())),
            InfType::Maybe(t) => Ok(Type::maybe(self.to_core_inner(t)?)),
            InfType::List(t) => Ok(Type::list(self.to_core_inner(t)?)),
            InfType::Unit => Ok(Type::Unit),
            InfType::Tuple(ts) => {
                let items = ts
                    .iter()
                    .map(|t| self.to_core_inner(t))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Type::Tuple(items))
            }
            InfType::Struct { id, name, args } => {
                let args = args
                    .iter()
                    .map(|t| self.to_core_inner(t))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Type::Struct {
                    id: *id,
                    name: name.clone(),
                    args,
                })
            }
            InfType::Enum { id, name, args } => {
                let args = args
                    .iter()
                    .map(|t| self.to_core_inner(t))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Type::Enum {
                    id: *id,
                    name: name.clone(),
                    args,
                })
            }
            InfType::Record(r) => {
                let mut fields = BTreeMap::new();
                for (k, v) in r {
                    fields.insert(k.clone(), self.to_core_inner(v)?);
                }
                Ok(Type::Record(RecordType::new(fields)))
            }
            InfType::Rel(r) => Ok(Type::rel(self.to_core_inner(r)?)),
            InfType::First(r) => Ok(Type::first(self.to_core_inner(r)?)),
            InfType::Materialized(t) => self.to_core_inner(t),
            InfType::One(r) => Ok(Type::one(self.to_core_inner(r)?)),
            InfType::Mod(t) => Ok(Type::mod_ty(self.to_core_inner(t)?)),
            InfType::Ptr(t) => Ok(Type::Ptr(Box::new(self.to_core_inner(t)?))),
            InfType::Fn { param, ret } => Ok(Type::Fn {
                param: Box::new(self.to_core_inner(param)?),
                ret: Box::new(self.to_core_inner(ret)?),
            }),
            InfType::Callback { param, ret } => Ok(Type::Callback {
                param: Box::new(self.to_core_inner(param)?),
                ret: Box::new(self.to_core_inner(ret)?),
            }),
            InfType::TypeParam { index, name } => Ok(Type::TypeParam {
                index: *index,
                name: name.clone(),
            }),
        }
    }

    fn peek_deep_resolve(&self, ty: &InfType) -> InfType {
        match ty {
            InfType::Var(id) => match self.bindings.get(id) {
                Some(bound) => self.peek_deep_resolve(bound),
                None => InfType::Var(*id),
            },
            InfType::Maybe(t) => InfType::maybe(self.peek_deep_resolve(t)),
            InfType::List(t) => InfType::list(self.peek_deep_resolve(t)),
            InfType::Rel(t) => InfType::rel(self.peek_deep_resolve(t)),
            InfType::First(t) => InfType::first(self.peek_deep_resolve(t)),
            InfType::One(t) => InfType::one(self.peek_deep_resolve(t)),
            InfType::Mod(t) => InfType::mod_ty(self.peek_deep_resolve(t)),
            InfType::Materialized(t) => InfType::materialized(self.peek_deep_resolve(t)),
            InfType::Ptr(t) => InfType::Ptr(Box::new(self.peek_deep_resolve(t))),
            InfType::Tuple(ts) => {
                InfType::Tuple(ts.iter().map(|t| self.peek_deep_resolve(t)).collect())
            }
            InfType::Struct { id, name, args } => InfType::Struct {
                id: *id,
                name: name.clone(),
                args: args.iter().map(|t| self.peek_deep_resolve(t)).collect(),
            },
            InfType::Enum { id, name, args } => InfType::Enum {
                id: *id,
                name: name.clone(),
                args: args.iter().map(|t| self.peek_deep_resolve(t)).collect(),
            },
            InfType::Record(r) => InfType::Record(
                r.iter()
                    .map(|(k, v)| (k.clone(), self.peek_deep_resolve(v)))
                    .collect(),
            ),
            InfType::Fn { param, ret } => InfType::Fn {
                param: Box::new(self.peek_deep_resolve(param)),
                ret: Box::new(self.peek_deep_resolve(ret)),
            },
            InfType::Callback { param, ret } => InfType::Callback {
                param: Box::new(self.peek_deep_resolve(param)),
                ret: Box::new(self.peek_deep_resolve(ret)),
            },
            other => other.clone(),
        }
    }

    pub fn fmt(&self, ty: &InfType) -> String {
        format!("{}", self.peek_deep_resolve(ty))
    }
}

impl fmt::Display for InfType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InfType::Var(id) => write!(f, "?T{id}"),
            InfType::Error => write!(f, "<error>"),
            InfType::Scalar(s) => write!(f, "{s}"),
            InfType::Maybe(t) => write!(f, "Maybe<{t}>"),
            InfType::List(t) => write!(f, "List<{t}>"),
            InfType::Unit => write!(f, "()"),
            InfType::Tuple(ts) => {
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
            InfType::Struct { name, args, .. } | InfType::Enum { name, args, .. } => {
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
            InfType::Record(r) => {
                write!(f, "{{")?;
                for (i, (k, v)) in r.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            InfType::Rel(r) => write!(f, "rel {r}"),
            InfType::First(r) => write!(f, "First<{r}>"),
            InfType::One(r) => write!(f, "One<{r}>"),
            InfType::Mod(t) => write!(f, "mod {t}"),
            InfType::Materialized(t) => write!(f, "materialized {t}"),
            InfType::Ptr(t) => write!(f, "*{t}"),
            InfType::Fn { param, ret } => write!(f, "fn({param}) -> {ret}"),
            InfType::Callback { param, ret } => write!(f, "\\{param} -> {ret}"),
            InfType::TypeParam { name, .. } => write!(f, "{name}"),
        }
    }
}

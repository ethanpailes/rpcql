use crate::error::RuntimeError;
use crate::subst::{inline_callback, AstBudget};
use crate::value::{CallbackValue, CellId, Closure, EnumPayload, Ptr, Value};
use rpcql_core::{
    BinOp, BlockIr, BuiltinFn, CaptureKind, CompiledModule, EnumVariantInitIr, EnumVariantKind,
    EnumVariantPatternIr, ExprIr, ExprIrKind, FnId, HostRuntime, InsertSourceIr, JoinKind,
    LValueIr, Literal, LocalDef, LocalId, ModPlan, ModPlanKind, OnConflictAction, OnConflictClause,
    ParamValue, PathStep, PatternIr,
    QueryCallbackIr, QueryParamIr, RecordType, RelGraph, RelId, RelNode, RelNodeKind, RelOpIr,
    ReturningClause, RowCardinality, RowId, ScalarIr, ScalarIrKind, StmtIr, StructId, Type, UnOp,
    EnumId,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Resource limits enforced during script-phase evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    pub max_steps: usize,
    pub max_call_depth: usize,
    pub max_ast_nodes: usize,
    pub max_arena_cells: usize,
    pub max_queries: usize,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            max_steps: 100_000,
            max_call_depth: 128,
            max_ast_nodes: 50_000,
            max_arena_cells: 10_000,
            max_queries: 128,
        }
    }
}

/// Output of evaluating a plain `rel R` `query` entry point.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalOutput<S> {
    pub graph: RelGraph,
    pub params: Vec<ParamValue<S>>,
    pub return_type: Type,
}

/// One staged relation/row query extracted from a `query` entry point's return value.
#[derive(Debug, Clone, PartialEq)]
pub struct QuerySlot {
    pub graph: RelGraph,
    pub row_type: RecordType,
    pub cardinality: RowCardinality,
}

/// Payload for an enum variant inside a [`ResultTemplate`], in declaration/tuple order.
#[derive(Debug, Clone, PartialEq)]
pub enum EnumTemplatePayload<S> {
    Unit,
    Tuple(Vec<ResultTemplate<S>>),
    Struct(Vec<(String, ResultTemplate<S>)>),
}

/// Script-phase return value with embedded `rel`/`First`/`One` values replaced by query slot
/// indices (`0..queries.len()`), matching the strict declaration-order execution sequence.
#[derive(Debug, Clone, PartialEq)]
pub enum ResultTemplate<S> {
    Scalar(S),
    Unknown,
    Unit,
    Tuple(Vec<ResultTemplate<S>>),
    List(Vec<ResultTemplate<S>>),
    Struct {
        struct_id: StructId,
        fields: Vec<(String, ResultTemplate<S>)>,
    },
    Enum {
        enum_id: EnumId,
        variant: String,
        payload: EnumTemplatePayload<S>,
    },
    Query(usize),
}

/// Output of evaluating a `query` entry point that may return any RPC-serializable value containing
/// zero or more `rel`, `First<R>`, or `One<R>` values.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalValueOutput<S> {
    pub queries: Vec<QuerySlot>,
    pub template: ResultTemplate<S>,
    pub params: Vec<ParamValue<S>>,
    pub return_type: Type,
}

/// Output of evaluating a `modify` entry point.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalModOutput<S> {
    pub plan: ModPlan,
    pub params: Vec<ParamValue<S>>,
    pub return_type: Type,
}

enum Flow<S> {
    Return(Value<S>),
    Break,
    Continue,
    Error(RuntimeError),
}

impl<S> From<RuntimeError> for Flow<S> {
    fn from(e: RuntimeError) -> Self {
        Flow::Error(e)
    }
}

type EvalResult<S, T = Value<S>> = Result<T, Flow<S>>;

enum Captured {
    Param(usize),
    Callback(CallbackValue),
}

/// Host callback interface implemented by `rpcql test` database runners to execute queries,
/// modifications, and ad-hoc `seed` statements inside `suite` `test` blocks.
pub trait TestDbHost<S> {
    fn exec_query(
        &mut self,
        module: &CompiledModule,
        query_name: &str,
        args: Vec<Value<S>>,
    ) -> Result<Value<S>, String>;

    fn exec_modify(
        &mut self,
        module: &CompiledModule,
        mod_name: &str,
        args: Vec<Value<S>>,
    ) -> Result<Value<S>, String>;

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<S>)>>,
    ) -> Result<(), String>;
}

/// Generic script-phase interpreter parameterized by a `HostRuntime`.
pub struct Interpreter<'a, R: HostRuntime> {
    module: &'a CompiledModule,
    runtime: &'a R,
    budgets: Budgets,
}

impl<'a, R: HostRuntime> Interpreter<'a, R> {
    pub fn new(module: &'a CompiledModule, runtime: &'a R) -> Self {
        Self {
            module,
            runtime,
            budgets: Budgets::default(),
        }
    }

    pub fn with_budgets(mut self, budgets: Budgets) -> Self {
        self.budgets = budgets;
        self
    }

    /// Evaluates a named `query` entry point with positional RPC arguments (matching `named_params`).
    pub fn eval_query(
        &self,
        name: &str,
        args: Vec<Value<R::Scalar>>,
    ) -> Result<EvalOutput<R::Scalar>, RuntimeError> {
        let Some(query) = self.module.queries.iter().find(|q| q.name == name) else {
            return Err(RuntimeError::UnknownQuery(name.to_string()));
        };
        if args.len() != query.named_params.len() {
            return Err(RuntimeError::WrongArgumentCount {
                expected: query.named_params.len(),
                found: args.len(),
            });
        }
        let packed = pack_args(args);
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        let val = state.run_body(&query.param, packed, &query.body, &query.locals)?;
        let (root, row_lock) = match val {
            Value::Rel(root) => (root, None),
            Value::Locked {
                rel,
                cardinality: RowCardinality::Many,
                lock,
            } => (rel, Some(lock)),
            _ => {
                return Err(RuntimeError::InternalTypeError(format!(
                    "query `{name}` did not evaluate to a relation"
                )));
            }
        };
        Ok(EvalOutput {
            graph: RelGraph {
                nodes: state.rel_nodes,
                root,
                row_lock,
            },
            params: state.params,
            return_type: query.return_type.clone(),
        })
    }

    /// Evaluates a named `query` entry point that may return any RPC-serializable value containing
    /// zero or more `rel`, `First<R>`, or `One<R>` values, extracting embedded queries in strict
    /// declaration/index order.
    pub fn eval_query_value(
        &self,
        name: &str,
        args: Vec<Value<R::Scalar>>,
    ) -> Result<EvalValueOutput<R::Scalar>, RuntimeError> {
        let Some(query) = self.module.queries.iter().find(|q| q.name == name) else {
            return Err(RuntimeError::UnknownQuery(name.to_string()));
        };
        if args.len() != query.named_params.len() {
            return Err(RuntimeError::WrongArgumentCount {
                expected: query.named_params.len(),
                found: args.len(),
            });
        }
        let packed = pack_args(args);
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        let val = state.run_body(&query.param, packed, &query.body, &query.locals)?;
        let mut queries = Vec::new();
        let template = extract_template(
            val,
            self.module,
            &state.rel_nodes,
            self.budgets.max_queries,
            &mut queries,
        )?;
        Ok(EvalValueOutput {
            queries,
            template,
            params: state.params,
            return_type: query.return_type.clone(),
        })
    }

    /// Evaluates a named `modify` entry point with positional RPC arguments (matching `named_params`).
    pub fn eval_modify(
        &self,
        name: &str,
        args: Vec<Value<R::Scalar>>,
    ) -> Result<EvalModOutput<R::Scalar>, RuntimeError> {
        let Some(modify) = self.module.modifications.iter().find(|m| m.name == name) else {
            return Err(RuntimeError::UnknownQuery(name.to_string()));
        };
        if args.len() != modify.named_params.len() {
            return Err(RuntimeError::WrongArgumentCount {
                expected: modify.named_params.len(),
                found: args.len(),
            });
        }
        let packed = pack_args(args);
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        let val = state.run_body(&modify.param, packed, &modify.body, &modify.locals)?;
        let Value::Mod(plan) = val else {
            return Err(RuntimeError::InternalTypeError(format!(
                "modify `{name}` did not evaluate to a modification"
            )));
        };
        Ok(EvalModOutput {
            plan: *plan,
            params: state.params,
            return_type: modify.return_type.clone(),
        })
    }

    /// Evaluates a named helper `fn` (useful for testing script helpers directly).
    pub fn eval_fn(
        &self,
        name: &str,
        arg: Value<R::Scalar>,
    ) -> Result<Value<R::Scalar>, RuntimeError> {
        let Some(func) = self.module.functions.iter().find(|f| f.name == name) else {
            return Err(RuntimeError::UnknownQuery(name.to_string()));
        };
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        state.run_body(&func.param, arg, &func.body, &func.locals)
    }

    /// Evaluates a standalone expression (e.g. a `db` seed cell or `params` case argument) with
    /// access to the module's helper `fn`s, structs, and enums.
    pub fn eval_expr_standalone(
        &self,
        expr: &ExprIr,
    ) -> Result<Value<R::Scalar>, RuntimeError> {
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        state.frames.push(Frame {
            slots: HashMap::new(),
            escaped: HashSet::new(),
        });
        match state.eval_expr(expr) {
            Ok(v) | Err(Flow::Return(v)) => Ok(v),
            Err(Flow::Error(e)) => Err(e),
            Err(Flow::Break | Flow::Continue) => Err(RuntimeError::InternalTypeError(
                "unexpected break/continue in standalone expression".to_string(),
            )),
        }
    }

    /// Executes a compiled `test` body against `host`.
    pub fn eval_test(
        &self,
        test: &rpcql_core::CompiledTest,
        args: Vec<Value<R::Scalar>>,
        host: &mut dyn TestDbHost<R::Scalar>,
    ) -> Result<(), RuntimeError> {
        let packed = match args.len() {
            0 => Value::Unit,
            1 => args.into_iter().next().unwrap(),
            _ => Value::Tuple(args),
        };
        let mut state = ExecState::new(self.module, self.runtime, self.budgets);
        state.test_host = Some(host);
        let _ = state.run_body(&test.param, packed, &test.body, &test.locals)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Slot<S> {
    Val(Value<S>),
    Cell(CellId),
}

struct Frame<S> {
    slots: HashMap<LocalId, Slot<S>>,
    escaped: HashSet<LocalId>,
}

enum Place {
    Local { id: LocalId, path: Vec<String> },
    Arena(Ptr),
}

struct ExecState<'a, R: HostRuntime> {
    module: &'a CompiledModule,
    rt: &'a R,
    budgets: Budgets,
    steps: usize,
    call_depth: usize,
    ast_budget: AstBudget,
    next_row_id: u32,
    rel_nodes: Vec<RelNode>,
    params: Vec<ParamValue<R::Scalar>>,
    arena: Vec<Value<R::Scalar>>,
    frames: Vec<Frame<R::Scalar>>,
    test_host: Option<&'a mut dyn TestDbHost<R::Scalar>>,
}

impl<'a, R: HostRuntime> ExecState<'a, R> {
    fn new(module: &'a CompiledModule, rt: &'a R, budgets: Budgets) -> Self {
        Self {
            module,
            rt,
            budgets,
            steps: 0,
            call_depth: 0,
            ast_budget: AstBudget {
                used: 0,
                max: budgets.max_ast_nodes,
            },
            next_row_id: 0,
            rel_nodes: Vec::new(),
            params: Vec::new(),
            arena: Vec::new(),
            frames: Vec::new(),
            test_host: None,
        }
    }

    fn tick(&mut self) -> EvalResult<R::Scalar, ()> {
        self.steps += 1;
        if self.steps > self.budgets.max_steps {
            Err(Flow::Error(RuntimeError::StepBudgetExceeded(
                self.budgets.max_steps,
            )))
        } else {
            Ok(())
        }
    }

    fn fresh_row_id(&mut self) -> RowId {
        let id = RowId(self.next_row_id);
        self.next_row_id += 1;
        id
    }

    fn push_rel(&mut self, kind: RelNodeKind, rel_ty: &Type) -> EvalResult<R::Scalar, RelId> {
        self.ast_budget.charge(1)?;
        let id = RelId(self.rel_nodes.len() as u32);
        let row_type = match rel_ty {
            Type::Rel(inner) => (**inner).clone(),
            other => other.clone(),
        };
        self.rel_nodes.push(RelNode { id, kind, row_type });
        Ok(id)
    }

    fn bool_val(&self, b: bool) -> EvalResult<R::Scalar> {
        let s = self
            .rt
            .from_literal(&Literal::Bool(b))
            .map_err(RuntimeError::HostError)?;
        Ok(Value::Scalar(s))
    }

    fn int_val(&self, n: i64) -> EvalResult<R::Scalar> {
        let s = self
            .rt
            .from_literal(&Literal::Int(n))
            .map_err(RuntimeError::HostError)?;
        Ok(Value::Scalar(s))
    }

    fn expect_bool(&self, v: &Value<R::Scalar>) -> Result<Option<bool>, RuntimeError> {
        match v {
            Value::Unknown => Ok(None),
            Value::Scalar(s) => self
                .rt
                .as_bool(s)
                .map(Some)
                .ok_or_else(|| RuntimeError::InternalTypeError("expected bool scalar".to_string())),
            _ => Err(RuntimeError::InternalTypeError(
                "expected bool value".to_string(),
            )),
        }
    }

    fn expect_int(&self, v: &Value<R::Scalar>) -> Result<i64, RuntimeError> {
        match v {
            Value::Scalar(s) => self
                .rt
                .as_int(s)
                .ok_or_else(|| RuntimeError::InternalTypeError("expected int scalar".to_string())),
            _ => Err(RuntimeError::InternalTypeError(
                "expected int value".to_string(),
            )),
        }
    }

    fn frame(&self) -> &Frame<R::Scalar> {
        self.frames.last().expect("frame stack must be non-empty")
    }

    fn frame_mut(&mut self) -> &mut Frame<R::Scalar> {
        self.frames
            .last_mut()
            .expect("frame stack must be non-empty")
    }

    fn alloc_cell(&mut self, val: Value<R::Scalar>) -> Result<CellId, RuntimeError> {
        if self.arena.len() >= self.budgets.max_arena_cells {
            return Err(RuntimeError::ArenaBudgetExceeded(
                self.budgets.max_arena_cells,
            ));
        }
        let id = CellId(self.arena.len());
        self.arena.push(val);
        Ok(id)
    }

    fn bind_in_frame(&mut self, bindings: HashMap<LocalId, Value<R::Scalar>>) -> Result<(), RuntimeError> {
        for (id, val) in bindings {
            let escaped = self.frame().escaped.contains(&id);
            let slot = if escaped {
                Slot::Cell(self.alloc_cell(val)?)
            } else {
                Slot::Val(val)
            };
            self.frame_mut().slots.insert(id, slot);
        }
        Ok(())
    }

    fn read_local(&self, id: LocalId) -> Result<Value<R::Scalar>, RuntimeError> {
        match self.frame().slots.get(&id) {
            Some(Slot::Val(v)) => Ok(v.clone()),
            Some(Slot::Cell(cid)) => Ok(self.arena[cid.0].clone()),
            None => Err(RuntimeError::InternalTypeError(format!(
                "unbound local {id:?}"
            ))),
        }
    }

    fn read_ptr(&self, ptr: &Ptr) -> Result<Value<R::Scalar>, RuntimeError> {
        let mut cur = &self.arena[ptr.cell.0];
        for f in &ptr.path {
            match cur {
                Value::Struct { fields, .. } => {
                    cur = fields.get(f).ok_or_else(|| {
                        RuntimeError::InternalTypeError(format!("missing struct field `{f}`"))
                    })?;
                }
                _ => {
                    return Err(RuntimeError::InternalTypeError(
                        "pointer field path on non-struct".to_string(),
                    ));
                }
            }
        }
        Ok(cur.clone())
    }

    fn resolve_place(&self, lv: &LValueIr) -> Result<Place, RuntimeError> {
        match lv {
            LValueIr::Local(id) => match self.frame().slots.get(id) {
                Some(Slot::Val(_)) => Ok(Place::Local {
                    id: *id,
                    path: Vec::new(),
                }),
                Some(Slot::Cell(cell)) => Ok(Place::Arena(Ptr {
                    cell: *cell,
                    path: Vec::new(),
                })),
                None => Err(RuntimeError::InternalTypeError(format!(
                    "unbound local {id:?}"
                ))),
            },
            LValueIr::Deref(inner) => {
                let p = self.resolve_place(inner)?;
                let val = match p {
                    Place::Local { id, path } => {
                        let base = self.read_local(id)?;
                        read_field_path(&base, &path)?
                    }
                    Place::Arena(ptr) => self.read_ptr(&ptr)?,
                };
                match val {
                    Value::Ptr(ptr) => Ok(Place::Arena(ptr)),
                    _ => Err(RuntimeError::InternalTypeError(
                        "dereferenced non-pointer in lvalue".to_string(),
                    )),
                }
            }
            LValueIr::Field { base, field } => {
                let mut p = self.resolve_place(base)?;
                match &mut p {
                    Place::Local { path, .. } => path.push(field.clone()),
                    Place::Arena(ptr) => ptr.path.push(field.clone()),
                }
                Ok(p)
            }
        }
    }

    fn run_body(
        &mut self,
        param: &PatternIr,
        arg: Value<R::Scalar>,
        body: &BlockIr,
        locals: &[LocalDef],
    ) -> Result<Value<R::Scalar>, RuntimeError> {
        self.call_depth += 1;
        if self.call_depth > self.budgets.max_call_depth {
            return Err(RuntimeError::CallDepthExceeded(self.budgets.max_call_depth));
        }
        let escaped: HashSet<LocalId> = locals.iter().filter(|l| l.escaped).map(|l| l.id).collect();
        self.frames.push(Frame {
            slots: HashMap::new(),
            escaped,
        });
        let mut tmp = HashMap::new();
        self.bind_irrefutable(param, arg, &mut tmp)?;
        self.bind_in_frame(tmp)?;
        let res = match self.eval_block(body) {
            Ok(v) | Err(Flow::Return(v)) => Ok(v),
            Err(Flow::Error(e)) => Err(e),
            Err(Flow::Break) => Err(RuntimeError::InternalTypeError(
                "`break` escaped loop".to_string(),
            )),
            Err(Flow::Continue) => Err(RuntimeError::InternalTypeError(
                "`continue` escaped loop".to_string(),
            )),
        };
        self.frames.pop();
        self.call_depth -= 1;
        res
    }

    fn call_fn(
        &mut self,
        fn_id: FnId,
        arg: Value<R::Scalar>,
    ) -> Result<Value<R::Scalar>, RuntimeError> {
        let func = self
            .module
            .functions
            .get(fn_id.0 as usize)
            .ok_or_else(|| RuntimeError::InternalTypeError(format!("invalid FnId {}", fn_id.0)))?;
        self.run_body(&func.param, arg, &func.body, &func.locals)
    }

    fn call_closure(
        &mut self,
        cl: Closure<R::Scalar>,
        arg: Value<R::Scalar>,
    ) -> Result<Value<R::Scalar>, RuntimeError> {
        self.call_depth += 1;
        if self.call_depth > self.budgets.max_call_depth {
            return Err(RuntimeError::CallDepthExceeded(self.budgets.max_call_depth));
        }
        // Closures share the enclosing top-level function's LocalId space, so inherit its escaped set.
        let escaped = self.frame().escaped.clone();
        let slots = cl
            .env
            .into_iter()
            .map(|(k, v)| (k, Slot::Val(v)))
            .collect();
        self.frames.push(Frame { slots, escaped });
        let mut tmp = HashMap::new();
        self.bind_irrefutable(&cl.param, arg, &mut tmp)?;
        self.bind_in_frame(tmp)?;
        let res = match self.eval_expr(&cl.body) {
            Ok(v) | Err(Flow::Return(v)) => Ok(v),
            Err(Flow::Error(e)) => Err(e),
            Err(Flow::Break) | Err(Flow::Continue) => Err(RuntimeError::InternalTypeError(
                "loop control escaped lambda".to_string(),
            )),
        };
        self.frames.pop();
        self.call_depth -= 1;
        res
    }

    fn bind_irrefutable(
        &self,
        pat: &PatternIr,
        val: Value<R::Scalar>,
        env: &mut HashMap<LocalId, Value<R::Scalar>>,
    ) -> Result<(), RuntimeError> {
        if !self.match_pattern(pat, &val, env)? {
            return Err(RuntimeError::InternalTypeError(
                "irrefutable pattern failed to match".to_string(),
            ));
        }
        Ok(())
    }

    fn eval_block(&mut self, block: &BlockIr) -> EvalResult<R::Scalar> {
        for stmt in &block.stmts {
            self.eval_stmt(stmt)?;
        }
        if let Some(tail) = &block.tail {
            self.eval_expr(tail)
        } else {
            Ok(Value::Unit)
        }
    }

    fn eval_stmt(&mut self, stmt: &StmtIr) -> EvalResult<R::Scalar, ()> {
        self.tick()?;
        match stmt {
            StmtIr::Let { pattern, value } => {
                let v = self.eval_expr(value)?;
                let mut tmp = HashMap::new();
                self.bind_irrefutable(pattern, v, &mut tmp)?;
                self.bind_in_frame(tmp)?;
                Ok(())
            }
            StmtIr::LetElse {
                pattern,
                value,
                unwrap_maybe,
                else_block,
            } => {
                let v = self.eval_expr(value)?;
                let mut tmp = HashMap::new();
                let matched = if *unwrap_maybe && matches!(v, Value::Unknown) {
                    false
                } else {
                    self.match_pattern(pattern, &v, &mut tmp)?
                };
                if matched {
                    self.bind_in_frame(tmp)?;
                    Ok(())
                } else {
                    self.eval_block(else_block)?;
                    Err(Flow::Error(RuntimeError::InternalTypeError(
                        "`let ... else` block did not diverge".to_string(),
                    )))
                }
            }
            StmtIr::Assign { target, value } => {
                let v = self.eval_expr(value)?;
                match self.resolve_place(target)? {
                    Place::Local { id, path } => {
                        let Some(Slot::Val(entry)) = self.frame_mut().slots.get_mut(&id) else {
                            return Err(Flow::Error(RuntimeError::InternalTypeError(
                                "missing unescaped local slot on assign".to_string(),
                            )));
                        };
                        assign_path(entry, &path, v)?;
                    }
                    Place::Arena(ptr) => {
                        let cell = &mut self.arena[ptr.cell.0];
                        assign_path(cell, &ptr.path, v)?;
                    }
                }
                Ok(())
            }
            StmtIr::Return(Some(e)) => Err(Flow::Return(self.eval_expr(e)?)),
            StmtIr::Return(None) => Err(Flow::Return(Value::Unit)),
            StmtIr::Break => Err(Flow::Break),
            StmtIr::Continue => Err(Flow::Continue),
            StmtIr::Expr(e) => {
                self.eval_expr(e)?;
                Ok(())
            }
        }
    }

    fn eval_expr(&mut self, expr: &ExprIr) -> EvalResult<R::Scalar> {
        self.tick()?;
        match &expr.kind {
            ExprIrKind::Literal(lit) => match lit {
                Literal::Unknown => Ok(Value::Unknown),
                Literal::Unit => Ok(Value::Unit),
                other => {
                    let s = self
                        .rt
                        .from_literal(other)
                        .map_err(RuntimeError::HostError)?;
                    Ok(Value::Scalar(s))
                }
            },
            ExprIrKind::Local(id) => Ok(self.read_local(*id)?),
            ExprIrKind::Table(name) => {
                let id = self.push_rel(
                    RelNodeKind::Scan {
                        table: name.clone(),
                    },
                    &expr.ty,
                )?;
                Ok(Value::Rel(id))
            }
            ExprIrKind::FnRef(id) => Ok(Value::Fn(*id)),
            ExprIrKind::Builtin(b) => Ok(Value::Builtin(b.clone())),
            ExprIrKind::EnumTupleCtor { enum_id, variant } => Ok(Value::EnumTupleCtor {
                enum_id: *enum_id,
                variant: variant.clone(),
            }),
            ExprIrKind::EnumVariant {
                enum_id,
                variant,
                fields,
            } => {
                let payload = match fields {
                    EnumVariantInitIr::Unit => EnumPayload::Unit,
                    EnumVariantInitIr::Tuple(es) => {
                        let mut vs = Vec::with_capacity(es.len());
                        for e in es {
                            vs.push(self.eval_expr(e)?);
                        }
                        EnumPayload::Tuple(vs)
                    }
                    EnumVariantInitIr::Struct(fs) => {
                        let mut map = BTreeMap::new();
                        for (k, e) in fs {
                            map.insert(k.clone(), self.eval_expr(e)?);
                        }
                        EnumPayload::Struct(map)
                    }
                };
                Ok(Value::Enum {
                    enum_id: *enum_id,
                    variant: variant.clone(),
                    payload,
                })
            }
            ExprIrKind::StructLit { struct_id, fields } => {
                let mut map = BTreeMap::new();
                for (k, e) in fields {
                    map.insert(k.clone(), self.eval_expr(e)?);
                }
                Ok(Value::Struct {
                    struct_id: *struct_id,
                    fields: map,
                })
            }
            ExprIrKind::RecordLit(fields) => {
                let mut map = BTreeMap::new();
                for (k, e) in fields {
                    map.insert(k.clone(), self.eval_expr(e)?);
                }
                Ok(Value::Record(map))
            }
            ExprIrKind::ListLit(es) => {
                let mut vs = Vec::with_capacity(es.len());
                for e in es {
                    vs.push(self.eval_expr(e)?);
                }
                Ok(Value::List(vs))
            }
            ExprIrKind::TupleLit(es) => {
                let mut vs = Vec::with_capacity(es.len());
                for e in es {
                    vs.push(self.eval_expr(e)?);
                }
                Ok(Value::Tuple(vs))
            }
            ExprIrKind::FieldAccess { base, field } => {
                let v = self.eval_expr(base)?;
                match v {
                    Value::Struct { mut fields, .. } | Value::Record(mut fields) => {
                        fields.remove(field).ok_or_else(|| {
                            Flow::Error(RuntimeError::InternalTypeError(format!(
                                "missing struct/record field `{field}`"
                            )))
                        })
                    }
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "field access on non-struct".to_string(),
                    ))),
                }
            }
            ExprIrKind::TupleAccess { base, index } => {
                let v = self.eval_expr(base)?;
                match v {
                    Value::Tuple(mut vs) if *index < vs.len() => Ok(vs.swap_remove(*index)),
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "tuple index out of bounds".to_string(),
                    ))),
                }
            }
            ExprIrKind::AddrOfPlace(lv) => match self.resolve_place(lv)? {
                Place::Arena(ptr) => Ok(Value::Ptr(ptr)),
                Place::Local { id, .. } => Err(Flow::Error(RuntimeError::InternalTypeError(
                    format!("took address of non-escaped local {id:?}"),
                ))),
            },
            ExprIrKind::AddrOfValue(inner) => {
                let v = self.eval_expr(inner)?;
                let cell = self.alloc_cell(v)?;
                Ok(Value::Ptr(Ptr {
                    cell,
                    path: Vec::new(),
                }))
            }
            ExprIrKind::Deref(inner) => {
                let v = self.eval_expr(inner)?;
                match v {
                    Value::Ptr(ptr) => Ok(self.read_ptr(&ptr)?),
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "dereference of non-pointer".to_string(),
                    ))),
                }
            }
            ExprIrKind::Unary { op, expr } => {
                let v = self.eval_expr(expr)?;
                match v {
                    Value::Unknown => Ok(Value::Unknown),
                    Value::Scalar(s) => match op {
                        UnOp::Not => {
                            let b = self.rt.as_bool(&s).ok_or_else(|| {
                                RuntimeError::InternalTypeError("expected bool".to_string())
                            })?;
                            self.bool_val(!b)
                        }
                        UnOp::Neg => {
                            let r = self
                                .rt
                                .eval_unop(UnOp::Neg, &s)
                                .map_err(RuntimeError::HostError)?;
                            Ok(Value::Scalar(r))
                        }
                    },
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "unary op on non-scalar".to_string(),
                    ))),
                }
            }
            ExprIrKind::Binary { op, left, right } => self.eval_binop(*op, left, right),
            ExprIrKind::Cast { expr, target } => match self.eval_expr(expr)? {
                Value::Unknown => Ok(Value::Unknown),
                Value::Scalar(s) => {
                    let cast_val = self
                        .rt
                        .eval_cast(&s, target)
                        .map_err(RuntimeError::HostError)?;
                    Ok(Value::Scalar(cast_val))
                }
                _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                    "cast on non-scalar".to_string(),
                ))),
            },
            ExprIrKind::Call { callee, arg } => {
                let c = self.eval_expr(callee)?;
                let a = self.eval_expr(arg)?;
                match c {
                    Value::Fn(id) => Ok(self.call_fn(id, a)?),
                    Value::Closure(cl) => Ok(self.call_closure(cl, a)?),
                    Value::EnumTupleCtor { enum_id, variant } => {
                        let arity = self
                            .module
                            .enums
                            .get(enum_id.0 as usize)
                            .and_then(|e| e.variants.iter().find(|v| v.name == variant))
                            .and_then(|v| match &v.kind {
                                EnumVariantKind::Tuple(ts) => Some(ts.len()),
                                _ => None,
                            })
                            .unwrap_or(1);
                        let vs = match arity {
                            0 => Vec::new(),
                            1 => vec![a],
                            _ => match a {
                                Value::Tuple(vs) => vs,
                                _ => {
                                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                                        "expected tuple arg for enum variant ctor".to_string(),
                                    )));
                                }
                            },
                        };
                        Ok(Value::Enum {
                            enum_id,
                            variant,
                            payload: EnumPayload::Tuple(vs),
                        })
                    }
                    Value::Builtin(b) => self.eval_builtin(&b, a),
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "attempted to call non-callable value".to_string(),
                    ))),
                }
            }
            ExprIrKind::Lambda {
                param,
                body,
                captures,
                ..
            } => {
                let mut env = HashMap::new();
                for cid in captures {
                    if let Ok(v) = self.read_local(*cid) {
                        env.insert(*cid, v);
                    }
                }
                Ok(Value::Closure(Closure {
                    param: param.clone(),
                    body: body.clone(),
                    env,
                }))
            }
            ExprIrKind::QueryCallback(cb) => {
                let materialized = self.eval_callback(cb)?;
                Ok(Value::Callback(materialized))
            }
            ExprIrKind::Block(b) => self.eval_block(b),
            ExprIrKind::If {
                cond,
                then_block,
                else_expr,
            } => {
                let cv = self.eval_expr(cond)?;
                let b = self.expect_bool(&cv)?.ok_or_else(|| {
                    RuntimeError::InternalTypeError("`if` condition was unknown".to_string())
                })?;
                if b {
                    self.eval_block(then_block)
                } else if let Some(el) = else_expr {
                    self.eval_expr(el)
                } else {
                    Ok(Value::Unit)
                }
            }
            ExprIrKind::IfLet {
                pattern,
                value,
                unwrap_maybe,
                then_block,
                else_expr,
            } => {
                let v = self.eval_expr(value)?;
                let mut tmp = HashMap::new();
                let matched = if *unwrap_maybe && matches!(v, Value::Unknown) {
                    false
                } else {
                    self.match_pattern(pattern, &v, &mut tmp)?
                };
                if matched {
                    self.bind_in_frame(tmp)?;
                    self.eval_block(then_block)
                } else if let Some(el) = else_expr {
                    self.eval_expr(el)
                } else {
                    Ok(Value::Unit)
                }
            }
            ExprIrKind::Match { scrutinee, arms } => {
                let sv = self.eval_expr(scrutinee)?;
                for arm in arms {
                    let mut tmp = HashMap::new();
                    if !self.match_pattern(&arm.pattern, &sv, &mut tmp)? {
                        continue;
                    }
                    if let Some(g) = &arm.guard {
                        let saved: Vec<(LocalId, Option<Slot<R::Scalar>>)> = tmp
                            .keys()
                            .map(|k| (*k, self.frame().slots.get(k).cloned()))
                            .collect();
                        self.bind_in_frame(tmp)?;
                        let gres = self.eval_expr(g);
                        let passed = match gres {
                            Ok(gv) => self.expect_bool(&gv)?.ok_or_else(|| {
                                RuntimeError::InternalTypeError(
                                    "match guard was unknown".to_string(),
                                )
                            })?,
                            Err(flow) => {
                                restore_bindings(&mut self.frame_mut().slots, saved);
                                return Err(flow);
                            }
                        };
                        if passed {
                            let res = self.eval_expr(&arm.body);
                            restore_bindings(&mut self.frame_mut().slots, saved);
                            return res;
                        } else {
                            restore_bindings(&mut self.frame_mut().slots, saved);
                            continue;
                        }
                    } else {
                        let saved: Vec<(LocalId, Option<Slot<R::Scalar>>)> = tmp
                            .keys()
                            .map(|k| (*k, self.frame().slots.get(k).cloned()))
                            .collect();
                        self.bind_in_frame(tmp)?;
                        let res = self.eval_expr(&arm.body);
                        restore_bindings(&mut self.frame_mut().slots, saved);
                        return res;
                    }
                }
                Err(Flow::Error(RuntimeError::NonExhaustiveMatch))
            }
            ExprIrKind::While { cond, body } => {
                loop {
                    self.tick()?;
                    let cv = self.eval_expr(cond)?;
                    let b = self.expect_bool(&cv)?.ok_or_else(|| {
                        RuntimeError::InternalTypeError("`while` condition was unknown".to_string())
                    })?;
                    if !b {
                        break;
                    }
                    match self.eval_block(body) {
                        Ok(_) | Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Ok(Value::Unit)
            }
            ExprIrKind::For {
                pattern,
                iter,
                body,
            } => {
                let iv = self.eval_expr(iter)?;
                let Value::List(items) = iv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "`for` iter was not a list".to_string(),
                    )));
                };
                for item in items {
                    self.tick()?;
                    let mut tmp = HashMap::new();
                    self.bind_irrefutable(pattern, item, &mut tmp)?;
                    self.bind_in_frame(tmp)?;
                    match self.eval_block(body) {
                        Ok(_) | Err(Flow::Continue) => {}
                        Err(Flow::Break) => break,
                        Err(flow) => return Err(flow),
                    }
                }
                Ok(Value::Unit)
            }
            ExprIrKind::RelOp { base, op } => self.eval_rel_op(base, op, &expr.ty),
            ExprIrKind::First(base) => {
                self.eval_row_cardinality(base, RowCardinality::Optional, 1)
            }
            ExprIrKind::One(base) => self.eval_row_cardinality(base, RowCardinality::One, 2),
            ExprIrKind::Lock { base, lock } => self.eval_lock(base, *lock),
            ExprIrKind::Insert { base, source } => self.eval_insert(base, source),
            ExprIrKind::Update { base, updater } => self.eval_update(base, updater),
            ExprIrKind::UpdateFrom {
                base,
                source,
                pred,
                updater,
            } => self.eval_update_from_join(base, source, pred, updater),
            ExprIrKind::Delete { base } => self.eval_delete(base),
            ExprIrKind::OnConflict {
                base,
                target,
                updater,
            } => self.eval_on_conflict(base, target, updater.as_deref()),
            ExprIrKind::Returning { base, proj } => self.eval_returning(base, proj, &expr.ty),
            ExprIrKind::ExecQuery { query, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr(a)?);
                }
                let module = self.module;
                let host = self.test_host.as_deref_mut().ok_or_else(|| {
                    Flow::Error(RuntimeError::InternalTypeError(
                        "query execution is only available inside `rpcql test`".to_string(),
                    ))
                })?;
                host.exec_query(module, query, vals)
                    .map_err(|msg| Flow::Error(RuntimeError::HostError(msg)))
            }
            ExprIrKind::ExecModify { modify, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr(a)?);
                }
                let module = self.module;
                let host = self.test_host.as_deref_mut().ok_or_else(|| {
                    Flow::Error(RuntimeError::InternalTypeError(
                        "modify execution is only available inside `rpcql test`".to_string(),
                    ))
                })?;
                host.exec_modify(module, modify, vals)
                    .map_err(|msg| Flow::Error(RuntimeError::HostError(msg)))
            }
            ExprIrKind::SeedTable { table, rows } => {
                let mut eval_rows = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut cols = Vec::with_capacity(row.len());
                    for (k, e) in row {
                        cols.push((k.clone(), self.eval_expr(e)?));
                    }
                    eval_rows.push(cols);
                }
                let host = self.test_host.as_deref_mut().ok_or_else(|| {
                    Flow::Error(RuntimeError::InternalTypeError(
                        "`seed` is only available inside `rpcql test`".to_string(),
                    ))
                })?;
                host.seed_rows(table, eval_rows)
                    .map_err(|msg| Flow::Error(RuntimeError::HostError(msg)))?;
                Ok(Value::Unit)
            }
            ExprIrKind::Assert {
                kind,
                args,
                message,
            } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr(a)?);
                }
                let msg_val = match message {
                    Some(m) => Some(self.eval_expr(m)?),
                    None => None,
                };
                let suffix = match &msg_val {
                    Some(v) => format!(": {}", format_value(v)),
                    None => String::new(),
                };
                match kind {
                    rpcql_core::AssertKind::True => {
                        let ok = match &vals[0] {
                            Value::Scalar(s) => self.rt.as_bool(s) == Some(true),
                            _ => false,
                        };
                        if !ok {
                            return Err(Flow::Error(RuntimeError::AssertionFailed(format!(
                                "`assert` evaluated to {}{suffix}",
                                format_value(&vals[0])
                            ))));
                        }
                    }
                    rpcql_core::AssertKind::Eq => {
                        if vals[0] != vals[1] {
                            return Err(Flow::Error(RuntimeError::AssertionFailed(format!(
                                "assert_eq failed{suffix}\n  actual:   {}\n  expected: {}",
                                format_value(&vals[0]),
                                format_value(&vals[1])
                            ))));
                        }
                    }
                    rpcql_core::AssertKind::Ne => {
                        if vals[0] == vals[1] {
                            return Err(Flow::Error(RuntimeError::AssertionFailed(format!(
                                "assert_ne failed{suffix}\n  both equal: {}",
                                format_value(&vals[0])
                            ))));
                        }
                    }
                    rpcql_core::AssertKind::BagEq => {
                        let (Value::List(actual), Value::List(expected)) = (&vals[0], &vals[1]) else {
                            return Err(Flow::Error(RuntimeError::InternalTypeError(
                                "assert_bag_eq requires two lists".to_string(),
                            )));
                        };
                        let mut ok = actual.len() == expected.len();
                        if ok {
                            let mut used = vec![false; actual.len()];
                            for exp_item in expected {
                                if let Some(pos) = actual
                                    .iter()
                                    .enumerate()
                                    .position(|(i, act)| !used[i] && act == exp_item)
                                {
                                    used[pos] = true;
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if !ok {
                            return Err(Flow::Error(RuntimeError::AssertionFailed(format!(
                                "assert_bag_eq failed{suffix}\n  actual:   {}\n  expected: {}",
                                format_value(&vals[0]),
                                format_value(&vals[1])
                            ))));
                        }
                    }
                }
                Ok(Value::Unit)
            }
            ExprIrKind::AssertErr { expr: inner } => match self.eval_expr(inner) {
                Err(Flow::Error(
                    RuntimeError::HostError(_)
                    | RuntimeError::DivisionByZero
                    | RuntimeError::NegativeLimit(_)
                    | RuntimeError::NegativeOffset(_)
                    | RuntimeError::WrongArgumentCount { .. }
                    | RuntimeError::AssertionFailed(_),
                )) => Ok(Value::Unit),
                Err(other) => Err(other),
                Ok(v) => Err(Flow::Error(RuntimeError::AssertionFailed(format!(
                    "assert_err failed: expected an error, but got {}",
                    format_value(&v)
                )))),
            },
        }
    }

    fn eval_binop(&mut self, op: BinOp, left: &ExprIr, right: &ExprIr) -> EvalResult<R::Scalar> {
        match op {
            BinOp::Coalesce => {
                let lv = self.eval_expr(left)?;
                if matches!(lv, Value::Unknown) {
                    self.eval_expr(right)
                } else {
                    Ok(lv)
                }
            }
            BinOp::And => {
                let lv = self.eval_expr(left)?;
                let lb = self.expect_bool(&lv)?;
                if lb == Some(false) {
                    return self.bool_val(false);
                }
                let rv = self.eval_expr(right)?;
                let rb = self.expect_bool(&rv)?;
                match (lb, rb) {
                    (Some(false), _) | (_, Some(false)) => self.bool_val(false),
                    (Some(true), Some(true)) => self.bool_val(true),
                    _ => Ok(Value::Unknown),
                }
            }
            BinOp::Or => {
                let lv = self.eval_expr(left)?;
                let lb = self.expect_bool(&lv)?;
                if lb == Some(true) {
                    return self.bool_val(true);
                }
                let rv = self.eval_expr(right)?;
                let rb = self.expect_bool(&rv)?;
                match (lb, rb) {
                    (Some(true), _) | (_, Some(true)) => self.bool_val(true),
                    (Some(false), Some(false)) => self.bool_val(false),
                    _ => Ok(Value::Unknown),
                }
            }
            BinOp::In => {
                let lv = self.eval_expr(left)?;
                let rv = self.eval_expr(right)?;
                let Value::List(items) = rv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "`in` RHS was not a list".to_string(),
                    )));
                };
                if items.is_empty() {
                    return self.bool_val(false);
                }
                let mut saw_unknown = matches!(lv, Value::Unknown);
                for it in &items {
                    if matches!(it, Value::Unknown) {
                        saw_unknown = true;
                    } else if !matches!(lv, Value::Unknown) && lv == *it {
                        return self.bool_val(true);
                    }
                }
                if saw_unknown {
                    Ok(Value::Unknown)
                } else {
                    self.bool_val(false)
                }
            }
            _ => {
                let lv = self.eval_expr(left)?;
                let rv = self.eval_expr(right)?;
                match (lv, rv) {
                    (Value::Unknown, _) | (_, Value::Unknown) => Ok(Value::Unknown),
                    (Value::Ptr(a), Value::Ptr(b)) if op.is_equality() => {
                        let eq = a == b;
                        self.bool_val(if op == BinOp::Eq { eq } else { !eq })
                    }
                    (Value::Scalar(ls), Value::Scalar(rs)) => {
                        if op.is_equality() {
                            let eq = ls == rs;
                            self.bool_val(if op == BinOp::Eq { eq } else { !eq })
                        } else if op.is_ordering() {
                            let ord = self
                                .rt
                                .cmp_scalar(&ls, &rs)
                                .map_err(RuntimeError::HostError)?;
                            let b = match op {
                                BinOp::Lt => ord == Ordering::Less,
                                BinOp::Le => ord != Ordering::Greater,
                                BinOp::Gt => ord == Ordering::Greater,
                                BinOp::Ge => ord != Ordering::Less,
                                _ => unreachable!(),
                            };
                            self.bool_val(b)
                        } else {
                            let res = self
                                .rt
                                .eval_binop(op, &ls, &rs)
                                .map_err(|msg| {
                                    if msg.contains("division by zero") {
                                        RuntimeError::DivisionByZero
                                    } else {
                                        RuntimeError::HostError(msg)
                                    }
                                })?;
                            Ok(Value::Scalar(res))
                        }
                    }
                    _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                        "binary op on non-scalar".to_string(),
                    ))),
                }
            }
        }
    }

    fn eval_builtin(&self, b: &BuiltinFn, arg: Value<R::Scalar>) -> EvalResult<R::Scalar> {
        match b {
            BuiltinFn::IsUnknown => self.bool_val(matches!(arg, Value::Unknown)),
            BuiltinFn::Len => match arg {
                Value::List(xs) => self.int_val(xs.len() as i64),
                _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                    "`len` expects list".to_string(),
                ))),
            },
            BuiltinFn::IsEmpty => match arg {
                Value::List(xs) => self.bool_val(xs.is_empty()),
                _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                    "`is_empty` expects list".to_string(),
                ))),
            },
            BuiltinFn::Append => match arg {
                Value::Tuple(mut vs) if vs.len() == 2 => {
                    let elem = vs.pop().unwrap();
                    let Value::List(mut xs) = vs.pop().unwrap() else {
                        return Err(Flow::Error(RuntimeError::InternalTypeError(
                            "`append` expects (list, elem)".to_string(),
                        )));
                    };
                    xs.push(elem);
                    Ok(Value::List(xs))
                }
                _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                    "`append` expects 2-tuple".to_string(),
                ))),
            },
            BuiltinFn::Concat => match arg {
                Value::Tuple(mut vs) if vs.len() == 2 => {
                    let Value::List(ys) = vs.pop().unwrap() else {
                        return Err(Flow::Error(RuntimeError::InternalTypeError(
                            "`concat` expects (list, list)".to_string(),
                        )));
                    };
                    let Value::List(mut xs) = vs.pop().unwrap() else {
                        return Err(Flow::Error(RuntimeError::InternalTypeError(
                            "`concat` expects (list, list)".to_string(),
                        )));
                    };
                    xs.extend(ys);
                    Ok(Value::List(xs))
                }
                _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                    "`concat` expects 2-tuple".to_string(),
                ))),
            },
        }
    }

    fn match_pattern(
        &self,
        pat: &PatternIr,
        val: &Value<R::Scalar>,
        out: &mut HashMap<LocalId, Value<R::Scalar>>,
    ) -> Result<bool, RuntimeError> {
        match pat {
            PatternIr::Wildcard => Ok(true),
            PatternIr::Binding(id) => {
                out.insert(*id, val.clone());
                Ok(true)
            }
            PatternIr::Literal(lit) => match lit {
                Literal::Unknown => Ok(matches!(val, Value::Unknown)),
                Literal::Unit => Ok(matches!(val, Value::Unit)),
                other => {
                    if matches!(val, Value::Unknown) {
                        return Ok(false);
                    }
                    let expected = self
                        .rt
                        .from_literal(other)
                        .map_err(RuntimeError::HostError)?;
                    Ok(matches!(val, Value::Scalar(s) if *s == expected))
                }
            },
            PatternIr::Tuple(ps) => match val {
                Value::Tuple(vs) if ps.len() == vs.len() => {
                    let mut tmp = HashMap::new();
                    for (p, v) in ps.iter().zip(vs.iter()) {
                        if !self.match_pattern(p, v, &mut tmp)? {
                            return Ok(false);
                        }
                    }
                    out.extend(tmp);
                    Ok(true)
                }
                _ => Ok(false),
            },
            PatternIr::Struct { fields, .. } => match val {
                Value::Struct { fields: vfs, .. } => {
                    let mut tmp = HashMap::new();
                    for (k, p) in fields {
                        let Some(v) = vfs.get(k) else {
                            return Ok(false);
                        };
                        if !self.match_pattern(p, v, &mut tmp)? {
                            return Ok(false);
                        }
                    }
                    out.extend(tmp);
                    Ok(true)
                }
                _ => Ok(false),
            },
            PatternIr::EnumVariant { variant, kind, .. } => match val {
                Value::Enum {
                    variant: vname,
                    payload,
                    ..
                } if vname == variant => match (kind, payload) {
                    (EnumVariantPatternIr::Unit, EnumPayload::Unit) => Ok(true),
                    (EnumVariantPatternIr::Tuple(ps), EnumPayload::Tuple(vs))
                        if ps.len() == vs.len() =>
                    {
                        let mut tmp = HashMap::new();
                        for (p, v) in ps.iter().zip(vs.iter()) {
                            if !self.match_pattern(p, v, &mut tmp)? {
                                return Ok(false);
                            }
                        }
                        out.extend(tmp);
                        Ok(true)
                    }
                    (EnumVariantPatternIr::Struct(pfs), EnumPayload::Struct(vfs)) => {
                        let mut tmp = HashMap::new();
                        for (k, p) in pfs {
                            let Some(v) = vfs.get(k) else {
                                return Ok(false);
                            };
                            if !self.match_pattern(p, v, &mut tmp)? {
                                return Ok(false);
                            }
                        }
                        out.extend(tmp);
                        Ok(true)
                    }
                    _ => Ok(false),
                },
                _ => Ok(false),
            },
            PatternIr::Or(alts) => {
                for alt in alts {
                    let mut tmp = HashMap::new();
                    if self.match_pattern(alt, val, &mut tmp)? {
                        out.extend(tmp);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    // ---- Query callback materialization & beta-reduction ----

    fn eval_callback(&mut self, cb: &QueryCallbackIr) -> Result<CallbackValue, RuntimeError> {
        let mut caps = Vec::with_capacity(cb.captures.len());
        for cap in &cb.captures {
            let mut val = self.read_local(cap.local)?;
            for step in &cap.path {
                val = match (val, step) {
                    (Value::Ptr(ptr), PathStep::Deref) => self.read_ptr(&ptr)?,
                    (Value::Struct { mut fields, .. }, PathStep::Field(f)) => {
                        fields.remove(f).ok_or_else(|| {
                            RuntimeError::InternalTypeError(format!(
                                "missing captured struct field `{f}`"
                            ))
                        })?
                    }
                    (Value::Tuple(mut vs), PathStep::TupleIndex(idx)) if *idx < vs.len() => {
                        vs.swap_remove(*idx)
                    }
                    _ => {
                        return Err(RuntimeError::InternalTypeError(
                            "invalid capture path".to_string(),
                        ));
                    }
                };
            }
            match cap.kind {
                CaptureKind::Scalar => {
                    let pv = match val {
                        Value::Scalar(s) => ParamValue::Scalar(s),
                        Value::Unknown => ParamValue::Unknown,
                        _ => {
                            return Err(RuntimeError::InternalTypeError(
                                "captured scalar was not a scalar".to_string(),
                            ));
                        }
                    };
                    let idx = self.params.len();
                    self.params.push(pv);
                    caps.push(Captured::Param(idx));
                }
                CaptureKind::List => {
                    let Value::List(items) = val else {
                        return Err(RuntimeError::InternalTypeError(
                            "captured list was not a list".to_string(),
                        ));
                    };
                    let mut pitems = Vec::with_capacity(items.len());
                    for it in items {
                        match it {
                            Value::Scalar(s) => pitems.push(Some(s)),
                            Value::Unknown => pitems.push(None),
                            _ => {
                                return Err(RuntimeError::InternalTypeError(
                                    "captured list element was not a scalar".to_string(),
                                ));
                            }
                        }
                    }
                    let idx = self.params.len();
                    self.params.push(ParamValue::List(pitems));
                    caps.push(Captured::Param(idx));
                }
                CaptureKind::Callback => {
                    let Value::Callback(inner_cb) = val else {
                        return Err(RuntimeError::InternalTypeError(
                            "captured callback was not a callback".to_string(),
                        ));
                    };
                    caps.push(Captured::Callback(inner_cb));
                }
            }
        }

        // Alpha-rename callback row parameters to fresh RowIds for hygiene.
        let mut row_map = HashMap::new();
        let fresh_param = match &cb.param {
            QueryParamIr::Wildcard => QueryParamIr::Wildcard,
            QueryParamIr::Row(old) => {
                let fresh = self.fresh_row_id();
                row_map.insert(*old, fresh);
                QueryParamIr::Row(fresh)
            }
            QueryParamIr::Tuple(olds) => {
                let mut freshes = Vec::with_capacity(olds.len());
                for old in olds {
                    let fresh = self.fresh_row_id();
                    row_map.insert(*old, fresh);
                    freshes.push(fresh);
                }
                QueryParamIr::Tuple(freshes)
            }
        };

        let body = materialize_scalar(&cb.body, &caps, &row_map, &mut self.ast_budget)?;
        Ok(CallbackValue {
            param: fresh_param,
            body,
        })
    }

    // ---- Modification operations ----

    #[inline(never)]
    fn eval_lock(&mut self, base: &ExprIr, lock: rpcql_core::RowLock) -> EvalResult<R::Scalar> {
        match self.eval_expr(base)? {
            Value::Rel(rel) => Ok(Value::Locked {
                rel,
                cardinality: RowCardinality::Many,
                lock,
            }),
            Value::Row { rel, cardinality } => Ok(Value::Locked {
                rel,
                cardinality,
                lock,
            }),
            Value::Locked { .. } => Err(Flow::Error(RuntimeError::InternalTypeError(
                "cannot apply row lock more than once".to_string(),
            ))),
            _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                "row lock receiver was not a relation or single-row query".to_string(),
            ))),
        }
    }

    fn eval_row_cardinality(
        &mut self,
        base: &ExprIr,
        cardinality: RowCardinality,
        limit: u64,
    ) -> EvalResult<R::Scalar> {
        let bv = self.eval_expr(base)?;
        let Value::Rel(input) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`first`/`one` receiver was not a relation".to_string(),
            )));
        };
        let row_ty = self.rel_nodes[input.0 as usize].row_type.clone();
        let limited = self.push_rel(RelNodeKind::Limit { input, count: limit }, &row_ty)?;
        Ok(Value::Row {
            rel: limited,
            cardinality,
        })
    }

    fn eval_insert(&mut self, base: &ExprIr, source: &InsertSourceIr) -> EvalResult<R::Scalar> {
        let bv = self.eval_expr(base)?;
        let Value::Rel(rel_id) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`insert` receiver was not a relation".to_string(),
            )));
        };
        let (table, row_type) = self.expect_scan_table(rel_id, "insert")?;
        let kind = match source {
            InsertSourceIr::Values(cb) => {
                let mat = self.eval_callback(cb).map_err(Flow::Error)?;
                let ScalarIrKind::RecordLit(items) = mat.body.kind else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "`insert` values did not evaluate to a record literal".to_string(),
                    )));
                };
                let (columns, values) = items.into_iter().unzip();
                ModPlanKind::InsertValues {
                    columns,
                    values,
                    on_conflict: None,
                }
            }
            InsertSourceIr::Rel(rel_expr) => {
                let rv = self.eval_expr(rel_expr)?;
                let Value::Rel(src_root) = rv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "`insert(rel)` source was not a relation".to_string(),
                    )));
                };
                let columns = match &self.rel_nodes[src_root.0 as usize].row_type {
                    Type::Record(rec) => rec.fields.keys().cloned().collect(),
                    _ => Vec::new(),
                };
                let source = RelGraph {
                    nodes: self.rel_nodes.clone(),
                    root: src_root,
                    row_lock: None,
                };
                ModPlanKind::InsertRel {
                    columns,
                    source,
                    on_conflict: None,
                }
            }
            InsertSourceIr::List { expr, columns } => {
                let lv = self.eval_expr(expr)?;
                let Value::List(items) = lv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "bulk `insert` source was not a list".to_string(),
                    )));
                };
                let col_names: Vec<String> = columns.iter().map(|(c, _)| c.clone()).collect();
                let mut rows = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Struct { mut fields, .. } = item else {
                        return Err(Flow::Error(RuntimeError::InternalTypeError(
                            "bulk `insert` list element was not a struct".to_string(),
                        )));
                    };
                    let mut row_scalars = Vec::with_capacity(columns.len());
                    for (col, ty) in columns {
                        let val = fields.remove(col).ok_or_else(|| {
                            Flow::Error(RuntimeError::InternalTypeError(format!(
                                "bulk `insert` struct missing field `{col}`"
                            )))
                        })?;
                        let pv = match val {
                            Value::Scalar(s) => ParamValue::Scalar(s),
                            Value::Unknown => ParamValue::Unknown,
                            _ => {
                                return Err(Flow::Error(RuntimeError::InternalTypeError(format!(
                                    "bulk `insert` field `{col}` was not a scalar or unknown"
                                ))));
                            }
                        };
                        let idx = self.params.len();
                        self.params.push(pv);
                        row_scalars.push(ScalarIr {
                            kind: ScalarIrKind::Param(idx),
                            ty: ty.clone(),
                        });
                    }
                    rows.push(row_scalars);
                }
                ModPlanKind::InsertMany {
                    columns: col_names,
                    rows,
                    on_conflict: None,
                }
            }
        };
        Ok(Value::Mod(Box::new(ModPlan {
            table,
            row_type,
            kind,
            returning: None,
        })))
    }

    fn extract_mod_target(
        &mut self,
        base: &ExprIr,
        op_name: &str,
    ) -> Result<
        (
            String,
            RecordType,
            Vec<(RowId, ScalarIr)>,
            Vec<rpcql_core::ModExistsFilter>,
        ),
        Flow<R::Scalar>,
    > {
        let bv = self.eval_expr(base)?;
        let Value::Rel(mut cur) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(format!(
                "`{op_name}` receiver was not a relation"
            ))));
        };
        let mut predicates = Vec::new();
        let mut exists_filters = Vec::new();
        let (table, row_type) = loop {
            match self.rel_nodes[cur.0 as usize].kind.clone() {
                RelNodeKind::Filter { input, row, pred } => {
                    predicates.push((row, pred));
                    cur = input;
                }
                RelNodeKind::Join {
                    kind: kind @ (JoinKind::Filter | JoinKind::Exclude),
                    left,
                    right,
                    left_row,
                    right_row,
                    pred,
                    ..
                } => {
                    let Some(pred) = pred else {
                        return Err(Flow::Error(RuntimeError::InternalTypeError(
                            "`filter_join`/`exclude_join` missing predicate".to_string(),
                        )));
                    };
                    exists_filters.push(rpcql_core::ModExistsFilter {
                        positive: kind == JoinKind::Filter,
                        source: RelGraph {
                            nodes: self.rel_nodes.clone(),
                            root: right,
                            row_lock: None,
                        },
                        left_row,
                        right_row,
                        pred,
                    });
                    cur = left;
                }
                RelNodeKind::Scan { table } => {
                    let rt = match &self.rel_nodes[cur.0 as usize].row_type {
                        Type::Record(rec) => rec.clone(),
                        _ => RecordType::empty(),
                    };
                    break (table, rt);
                }
                _ => {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(format!(
                        "`{op_name}` receiver was not a filtered base table"
                    ))));
                }
            }
        };
        predicates.reverse();
        exists_filters.reverse();
        Ok((table, row_type, predicates, exists_filters))
    }

    fn eval_update(&mut self, base: &ExprIr, updater: &ExprIr) -> EvalResult<R::Scalar> {
        let (table, row_type, predicates, exists_filters) =
            self.extract_mod_target(base, "update")?;

        let cb = self.expect_callback(updater)?;
        let row = self.single_row(&cb.param);
        let mut assigned = BTreeMap::new();
        collect_update_assignments(&cb.body, Some(row), "update", &mut assigned)
            .map_err(Flow::Error)?;
        let assignments = assigned.into_iter().collect();
        Ok(Value::Mod(Box::new(ModPlan {
            table,
            row_type,
            kind: ModPlanKind::Update {
                predicates,
                exists_filters,
                from: None,
                assignments,
                row,
            },
            returning: None,
        })))
    }

    #[inline(never)]
    fn eval_update_from_join(
        &mut self,
        base: &ExprIr,
        source: &ExprIr,
        pred: &ExprIr,
        updater: &ExprIr,
    ) -> EvalResult<R::Scalar> {
        let (table, row_type, predicates, exists_filters) =
            self.extract_mod_target(base, "update_from_join")?;
        let sv = self.eval_expr(source)?;
        let Value::Rel(src_id) = sv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`update_from_join` source was not a relation".to_string(),
            )));
        };
        let pred_cb = self.expect_callback(pred)?;
        let upd_cb = self.expect_callback(updater)?;
        let (row, source_row) = self.pair_rows(&pred_cb.param);
        let src_ty = self.rel_nodes[src_id.0 as usize].row_type.clone();
        let aligned_upd = inline_callback(
            &upd_cb,
            vec![
                ScalarIr {
                    kind: ScalarIrKind::Row(row),
                    ty: Type::Record(row_type.clone()),
                },
                ScalarIr {
                    kind: ScalarIrKind::Row(source_row),
                    ty: src_ty,
                },
            ],
            &mut self.ast_budget,
        )?;
        let mut assigned = BTreeMap::new();
        collect_update_assignments(&aligned_upd, Some(row), "update_from_join", &mut assigned)
            .map_err(Flow::Error)?;
        let assignments = assigned.into_iter().collect();
        let from = rpcql_core::ModUpdateFrom {
            source: RelGraph {
                nodes: self.rel_nodes.clone(),
                root: src_id,
                row_lock: None,
            },
            source_row,
            pred: pred_cb.body,
        };
        Ok(Value::Mod(Box::new(ModPlan {
            table,
            row_type,
            kind: ModPlanKind::Update {
                predicates,
                exists_filters,
                from: Some(Box::new(from)),
                assignments,
                row,
            },
            returning: None,
        })))
    }

    fn eval_delete(&mut self, base: &ExprIr) -> EvalResult<R::Scalar> {
        let (table, row_type, predicates, exists_filters) =
            self.extract_mod_target(base, "delete")?;
        Ok(Value::Mod(Box::new(ModPlan {
            table,
            row_type,
            kind: ModPlanKind::Delete {
                predicates,
                exists_filters,
            },
            returning: None,
        })))
    }

    fn eval_on_conflict(
        &mut self,
        base: &ExprIr,
        target: &[String],
        updater: Option<&ExprIr>,
    ) -> EvalResult<R::Scalar> {
        let bv = self.eval_expr(base)?;
        let Value::Mod(mut plan) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`on_conflict` receiver was not a modification".to_string(),
            )));
        };
        if plan.returning.is_some() {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`on_conflict` must be called before `returning`".to_string(),
            )));
        }
        let action = match updater {
            None => OnConflictAction::DoNothing,
            Some(upd_expr) => {
                let cb = self.expect_callback(upd_expr)?;
                let (existing_row, excluded_row) = self.pair_rows(&cb.param);
                let mut assigned = BTreeMap::new();
                collect_update_assignments(
                    &cb.body,
                    Some(existing_row),
                    "on_conflict",
                    &mut assigned,
                )
                .map_err(Flow::Error)?;
                OnConflictAction::DoUpdate {
                    existing_row,
                    excluded_row,
                    assignments: assigned.into_iter().collect(),
                }
            }
        };
        let clause = OnConflictClause {
            target: target.to_vec(),
            action,
        };
        match &mut plan.kind {
            ModPlanKind::InsertValues { on_conflict, .. }
            | ModPlanKind::InsertMany { on_conflict, .. }
            | ModPlanKind::InsertRel { on_conflict, .. } => {
                if on_conflict.is_some() {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "cannot call `on_conflict` more than once on an `insert`".to_string(),
                    )));
                }
                *on_conflict = Some(clause);
            }
            _ => {
                return Err(Flow::Error(RuntimeError::InternalTypeError(
                    "`on_conflict` can only be called on an `insert` modification".to_string(),
                )));
            }
        }
        Ok(Value::Mod(plan))
    }

    fn eval_returning(
        &mut self,
        base: &ExprIr,
        proj: &ExprIr,
        result_ty: &Type,
    ) -> EvalResult<R::Scalar> {
        let bv = self.eval_expr(base)?;
        let Value::Mod(mut plan) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "`returning` receiver was not a modification".to_string(),
            )));
        };
        let cb = self.expect_callback(proj)?;
        let row = self.single_row(&cb.param);
        let row_type = match result_ty {
            Type::Mod(inner) => match inner.as_ref() {
                Type::Rel(r) => (**r).clone(),
                _ => Type::Record(RecordType::empty()),
            },
            _ => Type::Record(RecordType::empty()),
        };
        plan.returning = Some(ReturningClause {
            row,
            proj: cb.body,
            row_type,
        });
        Ok(Value::Mod(plan))
    }

    fn expect_scan_table(
        &self,
        rel_id: RelId,
        op: &str,
    ) -> Result<(String, RecordType), Flow<R::Scalar>> {
        let node = &self.rel_nodes[rel_id.0 as usize];
        match &node.kind {
            RelNodeKind::Scan { table } => {
                let rt = match &node.row_type {
                    Type::Record(rec) => rec.clone(),
                    _ => RecordType::empty(),
                };
                Ok((table.clone(), rt))
            }
            _ => Err(Flow::Error(RuntimeError::InternalTypeError(format!(
                "`{op}` receiver was not a base table scan"
            )))),
        }
    }

    // ---- Relation operations ----

    fn eval_rel_op(
        &mut self,
        base: &ExprIr,
        op: &RelOpIr,
        result_ty: &Type,
    ) -> EvalResult<R::Scalar> {
        let bv = self.eval_expr(base)?;
        let Value::Rel(input) = bv else {
            return Err(Flow::Error(RuntimeError::InternalTypeError(
                "relation op base was not a relation".to_string(),
            )));
        };
        let node_kind = match op {
            RelOpIr::Filter { pred } => {
                let cb = self.expect_callback(pred)?;
                let row = self.single_row(&cb.param);
                RelNodeKind::Filter {
                    input,
                    row,
                    pred: cb.body,
                }
            }
            RelOpIr::Map { proj } => {
                let cb = self.expect_callback(proj)?;
                let row = self.single_row(&cb.param);
                RelNodeKind::Map {
                    input,
                    row,
                    proj: cb.body,
                }
            }
            RelOpIr::Join {
                kind,
                right,
                pred,
                proj,
                merged_keys,
            } => {
                let rv = self.eval_expr(right)?;
                let Value::Rel(right_id) = rv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "join RHS was not a relation".to_string(),
                    )));
                };
                let pred_cb = pred.as_ref().map(|p| self.expect_callback(p)).transpose()?;
                let proj_cb = proj.as_ref().map(|p| self.expect_callback(p)).transpose()?;
                let (left_row, right_row) = match (&pred_cb, &proj_cb) {
                    (Some(cb), _) => self.pair_rows(&cb.param),
                    (None, Some(cb)) => self.pair_rows(&cb.param),
                    (None, None) => (self.fresh_row_id(), self.fresh_row_id()),
                };
                let pred_ir = pred_cb.map(|cb| cb.body);
                let proj_ir = if let Some(cb) = proj_cb {
                    if pred_ir.is_some() {
                        // Align projection's row IDs with the predicate's `(left_row, right_row)`.
                        let left_ty = self.rel_nodes[input.0 as usize].row_type.clone();
                        let right_ty = self.rel_nodes[right_id.0 as usize].row_type.clone();
                        let l_adj = match kind {
                            JoinKind::Right | JoinKind::Outer => nullable_type(&left_ty),
                            _ => left_ty,
                        };
                        let r_adj = match kind {
                            JoinKind::Left | JoinKind::Outer => nullable_type(&right_ty),
                            _ => right_ty,
                        };
                        Some(inline_callback(
                            &cb,
                            vec![
                                ScalarIr {
                                    kind: ScalarIrKind::Row(left_row),
                                    ty: l_adj,
                                },
                                ScalarIr {
                                    kind: ScalarIrKind::Row(right_row),
                                    ty: r_adj,
                                },
                            ],
                            &mut self.ast_budget,
                        )?)
                    } else {
                        Some(cb.body)
                    }
                } else {
                    None
                };
                RelNodeKind::Join {
                    kind: *kind,
                    left: input,
                    right: right_id,
                    left_row,
                    right_row,
                    pred: pred_ir,
                    proj: proj_ir,
                    merged_keys: merged_keys.clone(),
                }
            }
            RelOpIr::GroupBy { keys, proj } => {
                let cb = self.eval_callback(proj)?;
                let row = self.single_row(&cb.param);
                RelNodeKind::GroupBy {
                    input,
                    row,
                    keys: keys.clone(),
                    proj: cb.body,
                }
            }
            RelOpIr::Aggregate { proj } => {
                let cb = self.eval_callback(proj)?;
                let row = self.single_row(&cb.param);
                RelNodeKind::Aggregate {
                    input,
                    row,
                    proj: cb.body,
                }
            }
            RelOpIr::Window {
                partition_by,
                order_by,
                frame,
                proj,
            } => {
                let cb = self.eval_callback(proj)?;
                let row = self.single_row(&cb.param);
                RelNodeKind::Window {
                    input,
                    row,
                    partition_by: partition_by.clone(),
                    order_by: order_by.clone(),
                    frame: *frame,
                    proj: cb.body,
                }
            }
            RelOpIr::Sort { keys } => RelNodeKind::Sort {
                input,
                keys: keys.clone(),
            },
            RelOpIr::Limit { count } => {
                let cv = self.eval_expr(count)?;
                let n = self.expect_int(&cv)?;
                if n < 0 {
                    return Err(Flow::Error(RuntimeError::NegativeLimit(n)));
                }
                RelNodeKind::Limit {
                    input,
                    count: n as u64,
                }
            }
            RelOpIr::Offset { count } => {
                let cv = self.eval_expr(count)?;
                let n = self.expect_int(&cv)?;
                if n < 0 {
                    return Err(Flow::Error(RuntimeError::NegativeOffset(n)));
                }
                RelNodeKind::Offset {
                    input,
                    count: n as u64,
                }
            }
            RelOpIr::Distinct => RelNodeKind::Distinct { input },
            RelOpIr::SetOp { kind, right } => {
                let rv = self.eval_expr(right)?;
                let Value::Rel(right_id) = rv else {
                    return Err(Flow::Error(RuntimeError::InternalTypeError(
                        "set op RHS was not a relation".to_string(),
                    )));
                };
                RelNodeKind::SetOp {
                    kind: *kind,
                    left: input,
                    right: right_id,
                }
            }
        };
        let id = self.push_rel(node_kind, result_ty)?;
        Ok(Value::Rel(id))
    }

    fn expect_callback(&mut self, expr: &ExprIr) -> EvalResult<R::Scalar, CallbackValue> {
        let v = self.eval_expr(expr)?;
        match v {
            Value::Callback(cb) => Ok(cb),
            _ => Err(Flow::Error(RuntimeError::InternalTypeError(
                "expected query callback".to_string(),
            ))),
        }
    }

    fn single_row(&mut self, param: &QueryParamIr) -> RowId {
        match param {
            QueryParamIr::Row(r) => *r,
            _ => self.fresh_row_id(),
        }
    }

    fn pair_rows(&mut self, param: &QueryParamIr) -> (RowId, RowId) {
        match param {
            QueryParamIr::Tuple(rs) if rs.len() == 2 => (rs[0], rs[1]),
            _ => (self.fresh_row_id(), self.fresh_row_id()),
        }
    }
}

fn materialize_scalar(
    s: &ScalarIr,
    caps: &[Captured],
    row_map: &HashMap<RowId, RowId>,
    budget: &mut AstBudget,
) -> Result<ScalarIr, RuntimeError> {
    budget.charge(1)?;
    let kind = match &s.kind {
        ScalarIrKind::Literal(l) => ScalarIrKind::Literal(l.clone()),
        ScalarIrKind::Param(i) => ScalarIrKind::Param(*i),
        ScalarIrKind::Row(rid) => ScalarIrKind::Row(*row_map.get(rid).unwrap_or(rid)),
        ScalarIrKind::Col { row, field } => ScalarIrKind::Col {
            row: *row_map.get(row).unwrap_or(row),
            field: field.clone(),
        },
        ScalarIrKind::Capture(idx) => match caps.get(*idx as usize) {
            Some(Captured::Param(p)) => ScalarIrKind::Param(*p),
            _ => {
                return Err(RuntimeError::InternalTypeError(format!(
                    "invalid scalar capture index {idx}"
                )));
            }
        },
        ScalarIrKind::InCapture { expr, capture } => {
            let e = materialize_scalar(expr, caps, row_map, budget)?;
            match caps.get(*capture as usize) {
                Some(Captured::Param(p)) => ScalarIrKind::InParam {
                    expr: Box::new(e),
                    param: *p,
                },
                _ => {
                    return Err(RuntimeError::InternalTypeError(format!(
                        "invalid list capture index {capture}"
                    )));
                }
            }
        }
        ScalarIrKind::InParam { expr, param } => ScalarIrKind::InParam {
            expr: Box::new(materialize_scalar(expr, caps, row_map, budget)?),
            param: *param,
        },
        ScalarIrKind::InList { expr, items } => ScalarIrKind::InList {
            expr: Box::new(materialize_scalar(expr, caps, row_map, budget)?),
            items: items
                .iter()
                .map(|it| materialize_scalar(it, caps, row_map, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::CallbackCall { capture, args } => {
            let mat_args = args
                .iter()
                .map(|a| materialize_scalar(a, caps, row_map, budget))
                .collect::<Result<Vec<_>, _>>()?;
            match caps.get(*capture as usize) {
                Some(Captured::Callback(cb)) => {
                    return inline_callback(cb, mat_args, budget);
                }
                _ => {
                    return Err(RuntimeError::InternalTypeError(format!(
                        "invalid callback capture index {capture}"
                    )));
                }
            }
        }
        ScalarIrKind::Unary { op, expr } => ScalarIrKind::Unary {
            op: *op,
            expr: Box::new(materialize_scalar(expr, caps, row_map, budget)?),
        },
        ScalarIrKind::Binary { op, left, right } => ScalarIrKind::Binary {
            op: *op,
            left: Box::new(materialize_scalar(left, caps, row_map, budget)?),
            right: Box::new(materialize_scalar(right, caps, row_map, budget)?),
        },
        ScalarIrKind::IsUnknown(expr) => {
            ScalarIrKind::IsUnknown(Box::new(materialize_scalar(expr, caps, row_map, budget)?))
        }
        ScalarIrKind::Cast { expr, target } => ScalarIrKind::Cast {
            expr: Box::new(materialize_scalar(expr, caps, row_map, budget)?),
            target: target.clone(),
        },
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => ScalarIrKind::If {
            cond: Box::new(materialize_scalar(cond, caps, row_map, budget)?),
            then_expr: Box::new(materialize_scalar(then_expr, caps, row_map, budget)?),
            else_expr: Box::new(materialize_scalar(else_expr, caps, row_map, budget)?),
        },
        ScalarIrKind::HostCall { name, args } => ScalarIrKind::HostCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| materialize_scalar(a, caps, row_map, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::WindowCall { kind, args } => ScalarIrKind::WindowCall {
            kind: *kind,
            args: args
                .iter()
                .map(|a| materialize_scalar(a, caps, row_map, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::Agg { kind, arg } => ScalarIrKind::Agg {
            kind: kind.clone(),
            arg: arg
                .as_ref()
                .map(|a| materialize_scalar(a, caps, row_map, budget).map(Box::new))
                .transpose()?,
        },
        ScalarIrKind::RecordLit(fs) => ScalarIrKind::RecordLit(
            fs.iter()
                .map(|(k, v)| Ok((k.clone(), materialize_scalar(v, caps, row_map, budget)?)))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => ScalarIrKind::RecordUpdate {
            base: Box::new(materialize_scalar(base, caps, row_map, budget)?),
            assigns: assigns
                .iter()
                .map(|(k, v)| Ok((k.clone(), materialize_scalar(v, caps, row_map, budget)?)))
                .collect::<Result<Vec<_>, _>>()?,
            removes: removes.clone(),
            renames: renames.clone(),
        },
    };
    Ok(ScalarIr {
        kind,
        ty: s.ty.clone(),
    })
}

fn pack_args<S>(mut args: Vec<Value<S>>) -> Value<S> {
    match args.len() {
        0 => Value::Unit,
        1 => args.pop().unwrap(),
        _ => Value::Tuple(args),
    }
}

fn assign_path<S>(
    target: &mut Value<S>,
    fields: &[String],
    value: Value<S>,
) -> Result<(), RuntimeError> {
    if fields.is_empty() {
        *target = value;
        return Ok(());
    }
    match target {
        Value::Struct { fields: map, .. } => {
            let entry = map.get_mut(&fields[0]).ok_or_else(|| {
                RuntimeError::InternalTypeError(format!("missing struct field `{}`", fields[0]))
            })?;
            assign_path(entry, &fields[1..], value)
        }
        _ => Err(RuntimeError::InternalTypeError(
            "field assignment on non-struct".to_string(),
        )),
    }
}

fn read_field_path<S: Clone>(
    val: &Value<S>,
    fields: &[String],
) -> Result<Value<S>, RuntimeError> {
    let mut cur = val;
    for f in fields {
        match cur {
            Value::Struct { fields: map, .. } => {
                cur = map.get(f).ok_or_else(|| {
                    RuntimeError::InternalTypeError(format!("missing struct field `{f}`"))
                })?;
            }
            _ => {
                return Err(RuntimeError::InternalTypeError(
                    "field access on non-struct".to_string(),
                ));
            }
        }
    }
    Ok(cur.clone())
}

fn restore_bindings<S>(
    slots: &mut HashMap<LocalId, Slot<S>>,
    saved: Vec<(LocalId, Option<Slot<S>>)>,
) {
    for (id, prev) in saved {
        if let Some(v) = prev {
            slots.insert(id, v);
        } else {
            slots.remove(&id);
        }
    }
}

fn nullable_type(ty: &Type) -> Type {
    match ty {
        Type::Record(r) => Type::Record(r.nullable()),
        other => other.clone(),
    }
}

fn collect_update_assignments(
    scalar: &ScalarIr,
    expected_base: Option<RowId>,
    op_name: &str,
    out: &mut BTreeMap<String, ScalarIr>,
) -> Result<(), RuntimeError> {
    match &scalar.kind {
        ScalarIrKind::Row(rid) => {
            if let Some(exp) = expected_base
                && *rid != exp
            {
                return Err(RuntimeError::InternalTypeError(format!(
                    "`{op_name}` callback must update the existing target row (first parameter)"
                )));
            }
            Ok(())
        }
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => {
            if !removes.is_empty() || !renames.is_empty() {
                return Err(RuntimeError::InternalTypeError(format!(
                    "`{op_name}` callback cannot contain column removals or renames"
                )));
            }
            collect_update_assignments(base, expected_base, op_name, out)?;
            for (col, expr) in assigns {
                out.insert(col.clone(), expr.clone());
            }
            Ok(())
        }
        _ => Err(RuntimeError::InternalTypeError(format!(
            "`{op_name}` callback did not reduce to a chain of record updates on the target row"
        ))),
    }
}

fn push_query_slot(
    root: RelId,
    cardinality: RowCardinality,
    rel_nodes: &[RelNode],
    max_queries: usize,
    queries: &mut Vec<QuerySlot>,
) -> Result<usize, RuntimeError> {
    if queries.len() >= max_queries {
        return Err(RuntimeError::QueryBudgetExceeded(max_queries));
    }
    let row_type = match &rel_nodes[root.0 as usize].row_type {
        Type::Record(rec) => rec.clone(),
        _ => RecordType::empty(),
    };
    let idx = queries.len();
    queries.push(QuerySlot {
        graph: RelGraph {
            nodes: rel_nodes.to_vec(),
            root,
            row_lock: None,
        },
        row_type,
        cardinality,
    });
    Ok(idx)
}

fn extract_template<S>(
    val: Value<S>,
    module: &CompiledModule,
    rel_nodes: &[RelNode],
    max_queries: usize,
    queries: &mut Vec<QuerySlot>,
) -> Result<ResultTemplate<S>, RuntimeError> {
    match val {
        Value::Scalar(s) => Ok(ResultTemplate::Scalar(s)),
        Value::Unknown => Ok(ResultTemplate::Unknown),
        Value::Unit => Ok(ResultTemplate::Unit),
        Value::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(extract_template(item, module, rel_nodes, max_queries, queries)?);
            }
            Ok(ResultTemplate::Tuple(out))
        }
        Value::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(extract_template(item, module, rel_nodes, max_queries, queries)?);
            }
            Ok(ResultTemplate::List(out))
        }
        Value::Struct {
            struct_id,
            mut fields,
        } => {
            let def = module
                .structs
                .iter()
                .find(|s| s.id == struct_id)
                .ok_or_else(|| {
                    RuntimeError::InternalTypeError(format!("unknown StructId {}", struct_id.0))
                })?;
            let mut ordered = Vec::with_capacity(def.fields.len());
            for fdef in &def.fields {
                let fval = fields.remove(&fdef.name).ok_or_else(|| {
                    RuntimeError::InternalTypeError(format!(
                        "struct `{}` missing field `{}`",
                        def.name, fdef.name
                    ))
                })?;
                ordered.push((
                    fdef.name.clone(),
                    extract_template(fval, module, rel_nodes, max_queries, queries)?,
                ));
            }
            Ok(ResultTemplate::Struct {
                struct_id,
                fields: ordered,
            })
        }
        Value::Enum {
            enum_id,
            variant,
            payload,
        } => {
            let tpl_payload = match payload {
                EnumPayload::Unit => EnumTemplatePayload::Unit,
                EnumPayload::Tuple(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(extract_template(
                            item,
                            module,
                            rel_nodes,
                            max_queries,
                            queries,
                        )?);
                    }
                    EnumTemplatePayload::Tuple(out)
                }
                EnumPayload::Struct(mut fields) => {
                    let def = module
                        .enums
                        .iter()
                        .find(|e| e.id == enum_id)
                        .ok_or_else(|| {
                            RuntimeError::InternalTypeError(format!(
                                "unknown EnumId {}",
                                enum_id.0
                            ))
                        })?;
                    let vdef = def
                        .variants
                        .iter()
                        .find(|v| v.name == variant)
                        .ok_or_else(|| {
                            RuntimeError::InternalTypeError(format!(
                                "enum `{}` missing variant `{variant}`",
                                def.name
                            ))
                        })?;
                    let mut ordered = Vec::new();
                    if let EnumVariantKind::Struct(fdefs) = &vdef.kind {
                        for fdef in fdefs {
                            let fval = fields.remove(&fdef.name).ok_or_else(|| {
                                RuntimeError::InternalTypeError(format!(
                                    "variant `{}::{variant}` missing field `{}`",
                                    def.name, fdef.name
                                ))
                            })?;
                            ordered.push((
                                fdef.name.clone(),
                                extract_template(
                                    fval,
                                    module,
                                    rel_nodes,
                                    max_queries,
                                    queries,
                                )?,
                            ));
                        }
                    }
                    EnumTemplatePayload::Struct(ordered)
                }
            };
            Ok(ResultTemplate::Enum {
                enum_id,
                variant,
                payload: tpl_payload,
            })
        }
        Value::Rel(root) => {
            let idx = push_query_slot(
                root,
                RowCardinality::Many,
                rel_nodes,
                max_queries,
                queries,
            )?;
            Ok(ResultTemplate::Query(idx))
        }
        Value::Row { rel, cardinality } => {
            let idx = push_query_slot(rel, cardinality, rel_nodes, max_queries, queries)?;
            Ok(ResultTemplate::Query(idx))
        }
        Value::Locked {
            rel,
            cardinality,
            lock,
        } => {
            let idx = push_query_slot(rel, cardinality, rel_nodes, max_queries, queries)?;
            queries[idx].graph.row_lock = Some(lock);
            Ok(ResultTemplate::Query(idx))
        }
        Value::Ptr(_)
        | Value::Record(_)
        | Value::Mod(_)
        | Value::Fn(_)
        | Value::Builtin(_)
        | Value::EnumTupleCtor { .. }
        | Value::Closure(_)
        | Value::Callback(_) => Err(RuntimeError::InternalTypeError(
            "query returned a non-serializable value".to_string(),
        )),
    }
}

/// Formats a runtime [`Value`] in a compact, human-readable form for test assertion messages.
pub fn format_value<S: std::fmt::Debug>(val: &Value<S>) -> String {
    match val {
        Value::Scalar(s) => format!("{s:?}"),
        Value::Unknown => "unknown".to_string(),
        Value::Unit => "()".to_string(),
        Value::Tuple(items) => {
            let parts: Vec<String> = items.iter().map(format_value).collect();
            format!("({})", parts.join(", "))
        }
        Value::List(items) => {
            let parts: Vec<String> = items.iter().map(format_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Record(fields) | Value::Struct { fields, .. } => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{k}: {}", format_value(v)))
                .collect();
            format!("{{ {} }}", parts.join(", "))
        }
        Value::Enum {
            variant, payload, ..
        } => match payload {
            EnumPayload::Unit => variant.clone(),
            EnumPayload::Tuple(items) => {
                let parts: Vec<String> = items.iter().map(format_value).collect();
                format!("{variant}({})", parts.join(", "))
            }
            EnumPayload::Struct(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", format_value(v)))
                    .collect();
                format!("{variant} {{ {} }}", parts.join(", "))
            }
        },
        Value::Ptr(_) => "<ptr>".to_string(),
        Value::Rel(_) => "<rel>".to_string(),
        Value::Locked { .. } => "<locked rel>".to_string(),
        Value::Row { .. } => "<row>".to_string(),
        Value::Mod(_) => "<mod>".to_string(),
        Value::Fn(_) => "<fn>".to_string(),
        Value::Builtin(_) => "<builtin>".to_string(),
        Value::EnumTupleCtor { variant, .. } => format!("<ctor {variant}>"),
        Value::Closure(_) => "<closure>".to_string(),
        Value::Callback(_) => "<callback>".to_string(),
    }
}

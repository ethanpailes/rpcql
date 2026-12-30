use crate::diag::Diagnostic;
use rpcql_core::{
    BlockIr, Catalog, CompiledModule, EnumVariantInitIr, EnumVariantPatternIr, ExprIr, ExprIrKind,
    FnId, LValueIr, LocalId, PatternIr, QueryCallbackIr, QueryParamIr, RelOpIr, RowId, ScalarIr,
    ScalarIrKind, ScriptFn, SetOpKind, Span, StmtIr, TableSchema, Type,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Checks that every top-level `query` explicitly projects its output columns (no unprojected
/// table scans / `SELECT *`) and computes the `Catalog` subset of tables and columns actually
/// referenced by the module's queries and transitively called helper functions.
pub fn analyze_module(
    module: &CompiledModule,
    catalog: &Catalog,
    query_spans: &HashMap<&str, Span>,
) -> Result<Catalog, Vec<Diagnostic>> {
    let fns: HashMap<FnId, &ScriptFn> = module.functions.iter().map(|f| (f.id, f)).collect();
    let mut analyzer = Analyzer {
        catalog,
        fns,
        referenced: BTreeMap::new(),
        call_stack: HashSet::new(),
    };
    let mut errors = Vec::new();

    for q in &module.queries {
        let mut locals = HashMap::new();
        let mut escaped = HashSet::new();
        let mut return_val: Option<AbsVal<'_>> = None;
        let tail_val = analyzer.eval_block(&q.body, &mut locals, &mut escaped, &mut return_val);

        let final_val = match (return_val, tail_val) {
            (Some(r), Some(t)) => merge_val(r, t),
            (Some(r), None) => r,
            (None, Some(t)) => t,
            (None, None) => AbsVal::Other,
        };

        if let AbsVal::Rel(info) = final_val {
            // Any column surviving to the query output is referenced.
            analyzer.mark_all(&info);
            if info.shape == RelShape::Implicit {
                let span = query_spans
                    .get(q.name.as_str())
                    .copied()
                    .unwrap_or_else(|| Span::new(0, 0));
                errors.push(
                    Diagnostic::error(
                        span,
                        format!(
                            "top-level query `{}` must explicitly project its output columns (e.g. via `.map(\\r -> {{ ... }})`) rather than returning an unprojected table scan",
                            q.name
                        ),
                    )
                    .with_note("unprojected table scans are allowed in intermediate expressions and helper `fn`s, but top-level queries must return a fixed, explicit column list"),
                );
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let mut out = Catalog::new();
    for (table_name, col_names) in analyzer.referenced {
        if let Some(full_tbl) = catalog.get(&table_name) {
            let mut columns = BTreeMap::new();
            for col in col_names {
                if let Some(ty) = full_tbl.columns.get(&col) {
                    columns.insert(col, ty.clone());
                }
            }
            out.add_table(TableSchema::new(table_name, columns));
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelShape {
    /// Every output column was explicitly named via a record literal.
    Explicit,
    /// Inherits unspecified columns from an underlying table scan.
    Implicit,
}

impl RelShape {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Explicit, Self::Explicit) => Self::Explicit,
            _ => Self::Implicit,
        }
    }
}

type ColOrigins = BTreeSet<(String, String)>;

#[derive(Debug, Clone)]
struct RelInfo {
    cols: BTreeMap<String, ColOrigins>,
    shape: RelShape,
}

impl RelInfo {
    fn from_table(table: &str, catalog: &Catalog) -> Self {
        let mut cols = BTreeMap::new();
        if let Some(t) = catalog.get(table) {
            for cname in t.columns.keys() {
                let mut set = BTreeSet::new();
                set.insert((table.to_string(), cname.clone()));
                cols.insert(cname.clone(), set);
            }
        }
        Self {
            cols,
            shape: RelShape::Implicit,
        }
    }

    fn implicit_empty() -> Self {
        Self {
            cols: BTreeMap::new(),
            shape: RelShape::Implicit,
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.shape = self.shape.merge(other.shape);
        for (k, v) in other.cols {
            self.cols.entry(k).or_default().extend(v);
        }
        self
    }
}

#[derive(Debug, Clone)]
struct CallbackSummary<'a> {
    /// Single literal callback when not merged across multiple branches/assignments.
    literal: Option<&'a QueryCallbackIr>,
    /// Field names accessed on the 1st (or only) row parameter.
    single_fields: BTreeSet<String>,
    /// Field names accessed on `(left, right)` row parameters for 2-arg join callbacks.
    pair_fields: (BTreeSet<String>, BTreeSet<String>),
    /// Conservative flag set if a callback may inspect arbitrary/all columns (e.g. `Row`).
    reads_all: bool,
    /// True if the callback always constructs an explicit `RecordLit`.
    explicit_proj: bool,
}

impl<'a> CallbackSummary<'a> {
    fn merge(mut self, other: Self) -> Self {
        self.literal = None;
        self.single_fields.extend(other.single_fields);
        self.pair_fields.0.extend(other.pair_fields.0);
        self.pair_fields.1.extend(other.pair_fields.1);
        self.reads_all |= other.reads_all;
        self.explicit_proj &= other.explicit_proj;
        self
    }
}

#[derive(Debug, Clone)]
enum AbsVal<'a> {
    Rel(RelInfo),
    Callback(CallbackSummary<'a>),
    Fn(FnId),
    Tuple(Vec<AbsVal<'a>>),
    Other,
}

fn merge_val<'a>(a: AbsVal<'a>, b: AbsVal<'a>) -> AbsVal<'a> {
    match (a, b) {
        (AbsVal::Rel(x), AbsVal::Rel(y)) => AbsVal::Rel(x.merge(y)),
        (AbsVal::Callback(x), AbsVal::Callback(y)) => AbsVal::Callback(x.merge(y)),
        (AbsVal::Tuple(xs), AbsVal::Tuple(ys)) if xs.len() == ys.len() => AbsVal::Tuple(
            xs.into_iter()
                .zip(ys)
                .map(|(x, y)| merge_val(x, y))
                .collect(),
        ),
        (AbsVal::Fn(f1), AbsVal::Fn(f2)) if f1 == f2 => AbsVal::Fn(f1),
        (AbsVal::Rel(x), _) | (_, AbsVal::Rel(x)) => AbsVal::Rel(RelInfo {
            cols: x.cols,
            shape: RelShape::Implicit,
        }),
        _ => AbsVal::Other,
    }
}

struct Analyzer<'a> {
    catalog: &'a Catalog,
    fns: HashMap<FnId, &'a ScriptFn>,
    referenced: BTreeMap<String, BTreeSet<String>>,
    call_stack: HashSet<FnId>,
}

impl<'a> Analyzer<'a> {
    fn mark_table(&mut self, table: &str) {
        self.referenced.entry(table.to_string()).or_default();
    }

    fn mark_origins(&mut self, origins: &ColOrigins) {
        for (t, c) in origins {
            self.referenced
                .entry(t.clone())
                .or_default()
                .insert(c.clone());
        }
    }

    fn mark_field(&mut self, rel: &RelInfo, field: &str) {
        if let Some(origins) = rel.cols.get(field) {
            self.mark_origins(origins);
        }
    }

    fn mark_all(&mut self, rel: &RelInfo) {
        for origins in rel.cols.values() {
            self.mark_origins(origins);
        }
    }

    fn mark_all_val(&mut self, val: &AbsVal<'a>) {
        match val {
            AbsVal::Rel(r) => self.mark_all(r),
            AbsVal::Tuple(ts) => {
                for t in ts {
                    self.mark_all_val(t);
                }
            }
            AbsVal::Callback(_) | AbsVal::Fn(_) | AbsVal::Other => {}
        }
    }

    fn bind_pattern(
        &self,
        pat: &PatternIr,
        val: AbsVal<'a>,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
    ) {
        match pat {
            PatternIr::Binding(id) => {
                locals.insert(*id, val);
            }
            PatternIr::Tuple(ps) => {
                if let AbsVal::Tuple(vs) = val
                    && vs.len() == ps.len()
                {
                    for (p, v) in ps.iter().zip(vs) {
                        self.bind_pattern(p, v, locals);
                    }
                    return;
                }
                for p in ps {
                    self.bind_pattern(p, AbsVal::Other, locals);
                }
            }
            PatternIr::Struct { fields, .. } => {
                for (_, p) in fields {
                    self.bind_pattern(p, AbsVal::Other, locals);
                }
            }
            PatternIr::EnumVariant { kind, .. } => match kind {
                EnumVariantPatternIr::Unit => {}
                EnumVariantPatternIr::Tuple(ps) => {
                    for p in ps {
                        self.bind_pattern(p, AbsVal::Other, locals);
                    }
                }
                EnumVariantPatternIr::Struct(fs) => {
                    for (_, p) in fs {
                        self.bind_pattern(p, AbsVal::Other, locals);
                    }
                }
            },
            PatternIr::Or(ps) => {
                for p in ps {
                    self.bind_pattern(p, val.clone(), locals);
                }
            }
            PatternIr::Wildcard | PatternIr::Literal(_) => {}
        }
    }

    fn eval_block(
        &mut self,
        block: &'a BlockIr,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
        escaped: &mut HashSet<LocalId>,
        return_val: &mut Option<AbsVal<'a>>,
    ) -> Option<AbsVal<'a>> {
        for stmt in &block.stmts {
            self.eval_stmt(stmt, locals, escaped, return_val);
        }
        block
            .tail
            .as_ref()
            .map(|t| self.eval_expr(t, locals, escaped, return_val))
    }

    fn eval_stmt(
        &mut self,
        stmt: &'a StmtIr,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
        escaped: &mut HashSet<LocalId>,
        return_val: &mut Option<AbsVal<'a>>,
    ) {
        match stmt {
            StmtIr::Let { pattern, value } => {
                let v = self.eval_expr(value, locals, escaped, return_val);
                self.bind_pattern(pattern, v, locals);
            }
            StmtIr::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                let v = self.eval_expr(value, locals, escaped, return_val);
                let mut else_locals = locals.clone();
                let _ = self.eval_block(else_block, &mut else_locals, escaped, return_val);
                self.bind_pattern(pattern, v, locals);
            }
            StmtIr::Assign { target, value } => {
                let v = self.eval_expr(value, locals, escaped, return_val);
                match target {
                    LValueIr::Local(id) => {
                        if escaped.contains(id) {
                            self.mark_all_val(&v);
                        }
                        locals.insert(*id, v);
                    }
                    LValueIr::Deref(_) | LValueIr::Field { .. } => {
                        self.mark_all_val(&v);
                    }
                }
            }
            StmtIr::Return(expr) => {
                if let Some(e) = expr {
                    let v = self.eval_expr(e, locals, escaped, return_val);
                    *return_val = Some(match return_val.take() {
                        Some(prev) => merge_val(prev, v),
                        None => v,
                    });
                }
            }
            StmtIr::Break | StmtIr::Continue => {}
            StmtIr::Expr(e) => {
                let _ = self.eval_expr(e, locals, escaped, return_val);
            }
        }
    }

    fn eval_expr(
        &mut self,
        expr: &'a ExprIr,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
        escaped: &mut HashSet<LocalId>,
        return_val: &mut Option<AbsVal<'a>>,
    ) -> AbsVal<'a> {
        match &expr.kind {
            ExprIrKind::Literal(_) | ExprIrKind::Builtin(_) | ExprIrKind::EnumTupleCtor { .. } => {
                AbsVal::Other
            }
            ExprIrKind::Table(name) => {
                self.mark_table(name);
                AbsVal::Rel(RelInfo::from_table(name, self.catalog))
            }
            ExprIrKind::FnRef(fid) => AbsVal::Fn(*fid),
            ExprIrKind::Local(id) => {
                let val = locals.get(id).cloned().unwrap_or(AbsVal::Other);
                if escaped.contains(id)
                    && let AbsVal::Rel(mut r) = val
                {
                    r.shape = RelShape::Implicit;
                    return AbsVal::Rel(r);
                }
                val
            }
            ExprIrKind::TupleLit(items) => AbsVal::Tuple(
                items
                    .iter()
                    .map(|it| self.eval_expr(it, locals, escaped, return_val))
                    .collect(),
            ),
            ExprIrKind::ListLit(items) => {
                for it in items {
                    let v = self.eval_expr(it, locals, escaped, return_val);
                    self.mark_all_val(&v);
                }
                AbsVal::Other
            }
            ExprIrKind::StructLit { fields, .. } => {
                for (_, e) in fields {
                    let v = self.eval_expr(e, locals, escaped, return_val);
                    self.mark_all_val(&v);
                }
                AbsVal::Other
            }
            ExprIrKind::EnumVariant { fields, .. } => {
                match fields {
                    EnumVariantInitIr::Unit => {}
                    EnumVariantInitIr::Tuple(es) => {
                        for e in es {
                            let v = self.eval_expr(e, locals, escaped, return_val);
                            self.mark_all_val(&v);
                        }
                    }
                    EnumVariantInitIr::Struct(fs) => {
                        for (_, e) in fs {
                            let v = self.eval_expr(e, locals, escaped, return_val);
                            self.mark_all_val(&v);
                        }
                    }
                }
                AbsVal::Other
            }
            ExprIrKind::FieldAccess { base, .. } => {
                let _ = self.eval_expr(base, locals, escaped, return_val);
                AbsVal::Other
            }
            ExprIrKind::TupleAccess { base, index } => {
                let b = self.eval_expr(base, locals, escaped, return_val);
                if let AbsVal::Tuple(mut ts) = b
                    && *index < ts.len()
                {
                    ts.swap_remove(*index)
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::Unary { expr: inner, .. } => {
                let _ = self.eval_expr(inner, locals, escaped, return_val);
                AbsVal::Other
            }
            ExprIrKind::Binary { left, right, .. } => {
                let _ = self.eval_expr(left, locals, escaped, return_val);
                let _ = self.eval_expr(right, locals, escaped, return_val);
                AbsVal::Other
            }
            ExprIrKind::AddrOfPlace(lv) => {
                if let Some(root) = lvalue_root_local(lv) {
                    escaped.insert(root);
                    if let Some(v) = locals.get(&root).cloned() {
                        self.mark_all_val(&v);
                    }
                }
                AbsVal::Other
            }
            ExprIrKind::AddrOfValue(inner) => {
                let v = self.eval_expr(inner, locals, escaped, return_val);
                self.mark_all_val(&v);
                AbsVal::Other
            }
            ExprIrKind::Deref(inner) => {
                let _ = self.eval_expr(inner, locals, escaped, return_val);
                if matches!(expr.ty, Type::Rel(_)) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::QueryCallback(cb) => AbsVal::Callback(summarize_callback(cb, locals)),
            ExprIrKind::Lambda { body, .. } => {
                let mut fn_locals = locals.clone();
                let mut fn_ret = None;
                let _ = self.eval_expr(body, &mut fn_locals, escaped, &mut fn_ret);
                AbsVal::Other
            }
            ExprIrKind::Block(b) => self
                .eval_block(b, locals, escaped, return_val)
                .unwrap_or(AbsVal::Other),
            ExprIrKind::If {
                cond,
                then_block,
                else_expr,
            } => {
                let _ = self.eval_expr(cond, locals, escaped, return_val);
                let mut then_locals = locals.clone();
                let tv = self.eval_block(then_block, &mut then_locals, escaped, return_val);
                let mut else_locals = locals.clone();
                let ev = else_expr
                    .as_ref()
                    .map(|e| self.eval_expr(e, &mut else_locals, escaped, return_val));
                merge_locals(locals, then_locals, else_locals);
                match (tv, ev) {
                    (Some(a), Some(b)) => merge_val(a, b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => AbsVal::Other,
                }
            }
            ExprIrKind::IfLet {
                pattern,
                value,
                then_block,
                else_expr,
                ..
            } => {
                let v = self.eval_expr(value, locals, escaped, return_val);
                let mut then_locals = locals.clone();
                self.bind_pattern(pattern, v, &mut then_locals);
                let tv = self.eval_block(then_block, &mut then_locals, escaped, return_val);
                let mut else_locals = locals.clone();
                let ev = else_expr
                    .as_ref()
                    .map(|e| self.eval_expr(e, &mut else_locals, escaped, return_val));
                merge_locals(locals, then_locals, else_locals);
                match (tv, ev) {
                    (Some(a), Some(b)) => merge_val(a, b),
                    (Some(a), None) => a,
                    (None, Some(b)) => b,
                    (None, None) => AbsVal::Other,
                }
            }
            ExprIrKind::Match { scrutinee, arms } => {
                let sv = self.eval_expr(scrutinee, locals, escaped, return_val);
                let mut out: Option<AbsVal<'a>> = None;
                let mut merged_locals: Option<HashMap<LocalId, AbsVal<'a>>> = None;
                for arm in arms {
                    let mut arm_locals = locals.clone();
                    self.bind_pattern(&arm.pattern, sv.clone(), &mut arm_locals);
                    if let Some(g) = &arm.guard {
                        let _ = self.eval_expr(g, &mut arm_locals, escaped, return_val);
                    }
                    let av = self.eval_expr(&arm.body, &mut arm_locals, escaped, return_val);
                    out = Some(match out {
                        Some(prev) => merge_val(prev, av),
                        None => av,
                    });
                    merged_locals = Some(match merged_locals {
                        Some(mut prev) => {
                            let base = prev.clone();
                            merge_locals(&mut prev, base, arm_locals);
                            prev
                        }
                        None => arm_locals,
                    });
                }
                if let Some(ml) = merged_locals {
                    *locals = ml;
                }
                out.unwrap_or(AbsVal::Other)
            }
            ExprIrKind::While { cond, body } => {
                let _ = self.eval_expr(cond, locals, escaped, return_val);
                let before = locals.clone();
                let mut body_locals = locals.clone();
                let _ = self.eval_block(body, &mut body_locals, escaped, return_val);
                merge_locals(locals, before, body_locals);
                AbsVal::Other
            }
            ExprIrKind::For {
                pattern,
                iter,
                body,
            } => {
                let _ = self.eval_expr(iter, locals, escaped, return_val);
                let before = locals.clone();
                let mut body_locals = locals.clone();
                self.bind_pattern(pattern, AbsVal::Other, &mut body_locals);
                let _ = self.eval_block(body, &mut body_locals, escaped, return_val);
                merge_locals(locals, before, body_locals);
                AbsVal::Other
            }
            ExprIrKind::Call { callee, arg } => {
                let cv = self.eval_expr(callee, locals, escaped, return_val);
                let av = self.eval_expr(arg, locals, escaped, return_val);
                if let AbsVal::Fn(fid) = cv
                    && let Some(func) = self.fns.get(&fid).copied()
                    && self.call_stack.insert(fid)
                {
                    let mut fn_locals = HashMap::new();
                    let mut fn_escaped = HashSet::new();
                    let mut fn_ret = None;
                    self.bind_pattern(&func.param, av, &mut fn_locals);
                    let tail = self.eval_block(
                        &func.body,
                        &mut fn_locals,
                        &mut fn_escaped,
                        &mut fn_ret,
                    );
                    self.call_stack.remove(&fid);
                    return match (fn_ret, tail) {
                        (Some(r), Some(t)) => merge_val(r, t),
                        (Some(r), None) => r,
                        (None, Some(t)) => t,
                        (None, None) => AbsVal::Other,
                    };
                }
                self.mark_all_val(&av);
                if matches!(expr.ty, Type::Rel(_)) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::RelOp { base, op } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let base_rel = match bv {
                    AbsVal::Rel(r) => r,
                    _ => RelInfo::implicit_empty(),
                };
                AbsVal::Rel(self.eval_rel_op(base_rel, op, locals, escaped, return_val))
            }
        }
    }

    fn eval_rel_op(
        &mut self,
        base: RelInfo,
        op: &'a RelOpIr,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
        escaped: &mut HashSet<LocalId>,
        return_val: &mut Option<AbsVal<'a>>,
    ) -> RelInfo {
        match op {
            RelOpIr::Filter { pred } => {
                let pv = self.eval_expr(pred, locals, escaped, return_val);
                self.apply_single_pred(&base, &pv, locals);
                base
            }
            RelOpIr::Sort { keys } => {
                for k in keys {
                    self.mark_field(&base, &k.field);
                }
                base
            }
            RelOpIr::Limit { count } | RelOpIr::Offset { count } => {
                let _ = self.eval_expr(count, locals, escaped, return_val);
                base
            }
            RelOpIr::Distinct => {
                self.mark_all(&base);
                base
            }
            RelOpIr::Map { proj } => {
                let pv = self.eval_expr(proj, locals, escaped, return_val);
                self.apply_single_proj(&base, &pv, locals)
            }
            RelOpIr::GroupBy { keys, proj } => {
                for k in keys {
                    self.mark_field(&base, k);
                }
                let cb = summarize_callback(proj, locals);
                self.apply_single_proj(&base, &AbsVal::Callback(cb), locals)
            }
            RelOpIr::Aggregate { proj } => {
                let cb = summarize_callback(proj, locals);
                self.apply_single_proj(&base, &AbsVal::Callback(cb), locals)
            }
            RelOpIr::Join {
                right,
                pred,
                proj,
                ..
            } => {
                let rv = self.eval_expr(right, locals, escaped, return_val);
                let right_rel = match rv {
                    AbsVal::Rel(r) => r,
                    _ => RelInfo::implicit_empty(),
                };
                if let Some(p) = pred {
                    let pv = self.eval_expr(p, locals, escaped, return_val);
                    self.apply_pair_pred(&base, &right_rel, &pv, locals);
                }
                if let Some(p) = proj {
                    let pv = self.eval_expr(p, locals, escaped, return_val);
                    self.apply_pair_proj(&base, &right_rel, &pv, locals)
                } else {
                    base.merge(right_rel)
                }
            }
            RelOpIr::SetOp { kind, right } => {
                let rv = self.eval_expr(right, locals, escaped, return_val);
                let right_rel = match rv {
                    AbsVal::Rel(r) => r,
                    _ => RelInfo::implicit_empty(),
                };
                if !matches!(kind, SetOpKind::UnionAll) {
                    self.mark_all(&base);
                    self.mark_all(&right_rel);
                }
                base.merge(right_rel)
            }
        }
    }

    fn apply_single_pred(
        &mut self,
        base: &RelInfo,
        pred: &AbsVal<'a>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match pred {
            AbsVal::Callback(cb) => {
                if cb.reads_all {
                    self.mark_all(base);
                }
                if let Some(lit) = cb.literal {
                    let rows = single_row_map(&lit.param, base);
                    self.mark_scalar(&lit.body, lit, &rows, locals);
                } else {
                    for f in &cb.single_fields {
                        self.mark_field(base, f);
                    }
                }
            }
            _ => self.mark_all(base),
        }
    }

    fn apply_pair_pred(
        &mut self,
        left: &RelInfo,
        right: &RelInfo,
        pred: &AbsVal<'a>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match pred {
            AbsVal::Callback(cb) => {
                if cb.reads_all {
                    self.mark_all(left);
                    self.mark_all(right);
                }
                if let Some(lit) = cb.literal {
                    let rows = pair_row_map(&lit.param, left, right);
                    self.mark_scalar(&lit.body, lit, &rows, locals);
                } else {
                    for f in &cb.pair_fields.0 {
                        self.mark_field(left, f);
                    }
                    for f in &cb.pair_fields.1 {
                        self.mark_field(right, f);
                    }
                }
            }
            _ => {
                self.mark_all(left);
                self.mark_all(right);
            }
        }
    }

    fn apply_single_proj(
        &mut self,
        base: &RelInfo,
        proj: &AbsVal<'a>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) -> RelInfo {
        match proj {
            AbsVal::Callback(cb) => {
                if let Some(lit) = cb.literal {
                    let rows = single_row_map(&lit.param, base);
                    self.eval_proj_scalar(&lit.body, lit, &rows, locals)
                } else {
                    self.mark_all(base);
                    RelInfo {
                        cols: BTreeMap::new(),
                        shape: if cb.explicit_proj {
                            RelShape::Explicit
                        } else {
                            RelShape::Implicit
                        },
                    }
                }
            }
            _ => {
                self.mark_all(base);
                RelInfo::implicit_empty()
            }
        }
    }

    fn apply_pair_proj(
        &mut self,
        left: &RelInfo,
        right: &RelInfo,
        proj: &AbsVal<'a>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) -> RelInfo {
        match proj {
            AbsVal::Callback(cb) => {
                if let Some(lit) = cb.literal {
                    let rows = pair_row_map(&lit.param, left, right);
                    self.eval_proj_scalar(&lit.body, lit, &rows, locals)
                } else {
                    self.mark_all(left);
                    self.mark_all(right);
                    RelInfo {
                        cols: BTreeMap::new(),
                        shape: if cb.explicit_proj {
                            RelShape::Explicit
                        } else {
                            RelShape::Implicit
                        },
                    }
                }
            }
            _ => {
                self.mark_all(left);
                self.mark_all(right);
                RelInfo::implicit_empty()
            }
        }
    }

    fn eval_proj_scalar(
        &mut self,
        s: &ScalarIr,
        cb: &QueryCallbackIr,
        rows: &HashMap<RowId, &RelInfo>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) -> RelInfo {
        match &s.kind {
            ScalarIrKind::RecordLit(items) => {
                let mut cols = BTreeMap::new();
                for (name, expr) in items {
                    self.mark_scalar(expr, cb, rows, locals);
                    let origins = match &expr.kind {
                        ScalarIrKind::Col { row, field } => rows
                            .get(row)
                            .and_then(|r| r.cols.get(field))
                            .cloned()
                            .unwrap_or_default(),
                        _ => BTreeSet::new(),
                    };
                    cols.insert(name.clone(), origins);
                }
                RelInfo {
                    cols,
                    shape: RelShape::Explicit,
                }
            }
            ScalarIrKind::Row(rid) => rows
                .get(rid)
                .map(|r| (*r).clone())
                .unwrap_or_else(RelInfo::implicit_empty),
            ScalarIrKind::RecordUpdate {
                base,
                assigns,
                removes,
                renames,
            } => {
                let mut info = self.eval_proj_scalar(base, cb, rows, locals);
                let orig = info.cols.clone();
                for rem in removes {
                    info.cols.remove(rem);
                }
                for (from, _) in renames {
                    info.cols.remove(from);
                }
                for (from, to) in renames {
                    if let Some(o) = orig.get(from) {
                        info.cols.insert(to.clone(), o.clone());
                    }
                }
                for (k, expr) in assigns {
                    self.mark_scalar(expr, cb, rows, locals);
                    let origins = match &expr.kind {
                        ScalarIrKind::Col { row, field } => rows
                            .get(row)
                            .and_then(|r| r.cols.get(field))
                            .cloned()
                            .unwrap_or_default(),
                        _ => BTreeSet::new(),
                    };
                    info.cols.insert(k.clone(), origins);
                }
                info
            }
            _ => {
                self.mark_scalar(s, cb, rows, locals);
                RelInfo::implicit_empty()
            }
        }
    }

    fn mark_scalar(
        &mut self,
        s: &ScalarIr,
        cb: &QueryCallbackIr,
        rows: &HashMap<RowId, &RelInfo>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match &s.kind {
            ScalarIrKind::Col { row, field } => {
                if let Some(r) = rows.get(row) {
                    self.mark_field(r, field);
                }
            }
            ScalarIrKind::Row(rid) => {
                if let Some(r) = rows.get(rid) {
                    self.mark_all(r);
                }
            }
            ScalarIrKind::Literal(_) | ScalarIrKind::Capture(_) | ScalarIrKind::Param(_) => {}
            ScalarIrKind::Unary { expr, .. } | ScalarIrKind::IsUnknown(expr) => {
                self.mark_scalar(expr, cb, rows, locals);
            }
            ScalarIrKind::Binary { left, right, .. } => {
                self.mark_scalar(left, cb, rows, locals);
                self.mark_scalar(right, cb, rows, locals);
            }
            ScalarIrKind::InList { expr, items } => {
                self.mark_scalar(expr, cb, rows, locals);
                for it in items {
                    self.mark_scalar(it, cb, rows, locals);
                }
            }
            ScalarIrKind::InCapture { expr, .. } | ScalarIrKind::InParam { expr, .. } => {
                self.mark_scalar(expr, cb, rows, locals);
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.mark_scalar(cond, cb, rows, locals);
                self.mark_scalar(then_expr, cb, rows, locals);
                self.mark_scalar(else_expr, cb, rows, locals);
            }
            ScalarIrKind::HostCall { args, .. } => {
                for a in args {
                    self.mark_scalar(a, cb, rows, locals);
                }
            }
            ScalarIrKind::Agg { arg, .. } => {
                if let Some(a) = arg {
                    self.mark_scalar(a, cb, rows, locals);
                }
            }
            ScalarIrKind::CallbackCall { capture, args } => {
                if let Some(cap) = cb.captures.iter().find(|c| c.index == *capture)
                    && let Some(AbsVal::Callback(callee)) = locals.get(&cap.local)
                {
                    if args.len() == 1
                        && let ScalarIrKind::Row(rid) = args[0].kind
                        && let Some(r) = rows.get(&rid)
                    {
                        if callee.reads_all {
                            self.mark_all(r);
                        } else {
                            for f in &callee.single_fields {
                                self.mark_field(r, f);
                            }
                        }
                        return;
                    }
                    if args.len() == 2
                        && let (ScalarIrKind::Row(l), ScalarIrKind::Row(rr)) =
                            (args[0].kind.clone(), args[1].kind.clone())
                        && let (Some(lr), Some(rr_info)) = (rows.get(&l), rows.get(&rr))
                    {
                        if callee.reads_all {
                            self.mark_all(lr);
                            self.mark_all(rr_info);
                        } else {
                            for f in &callee.pair_fields.0 {
                                self.mark_field(lr, f);
                            }
                            for f in &callee.pair_fields.1 {
                                self.mark_field(rr_info, f);
                            }
                        }
                        return;
                    }
                }
                for a in args {
                    self.mark_scalar(a, cb, rows, locals);
                }
            }
            ScalarIrKind::RecordLit(items) => {
                for (_, e) in items {
                    self.mark_scalar(e, cb, rows, locals);
                }
            }
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                self.mark_scalar(base, cb, rows, locals);
                for (_, e) in assigns {
                    self.mark_scalar(e, cb, rows, locals);
                }
            }
        }
    }
}

fn single_row_map<'a>(param: &QueryParamIr, base: &'a RelInfo) -> HashMap<RowId, &'a RelInfo> {
    let mut map = HashMap::new();
    if let QueryParamIr::Row(rid) = param {
        map.insert(*rid, base);
    }
    map
}

fn pair_row_map<'a>(
    param: &QueryParamIr,
    left: &'a RelInfo,
    right: &'a RelInfo,
) -> HashMap<RowId, &'a RelInfo> {
    let mut map = HashMap::new();
    if let QueryParamIr::Tuple(rids) = param
        && rids.len() == 2
    {
        map.insert(rids[0], left);
        map.insert(rids[1], right);
    }
    map
}

fn summarize_callback<'a>(
    cb: &'a QueryCallbackIr,
    locals: &HashMap<LocalId, AbsVal<'a>>,
) -> CallbackSummary<'a> {
    let mut summary = CallbackSummary {
        literal: Some(cb),
        single_fields: BTreeSet::new(),
        pair_fields: (BTreeSet::new(), BTreeSet::new()),
        reads_all: false,
        explicit_proj: matches!(cb.body.kind, ScalarIrKind::RecordLit(_)),
    };
    collect_cb_fields(&cb.body, cb, locals, &mut summary);
    summary
}

fn collect_cb_fields<'a>(
    s: &ScalarIr,
    cb: &QueryCallbackIr,
    locals: &HashMap<LocalId, AbsVal<'a>>,
    out: &mut CallbackSummary<'a>,
) {
    match &s.kind {
        ScalarIrKind::Col { row, field } => match &cb.param {
            QueryParamIr::Row(r) if r == row => {
                out.single_fields.insert(field.clone());
            }
            QueryParamIr::Tuple(rs) if rs.len() == 2 => {
                if rs[0] == *row {
                    out.pair_fields.0.insert(field.clone());
                } else if rs[1] == *row {
                    out.pair_fields.1.insert(field.clone());
                }
            }
            _ => {}
        },
        ScalarIrKind::Row(_) => {
            out.reads_all = true;
        }
        ScalarIrKind::CallbackCall { capture, args } => {
            if let Some(cap) = cb.captures.iter().find(|c| c.index == *capture)
                && let Some(AbsVal::Callback(callee)) = locals.get(&cap.local)
            {
                if callee.reads_all {
                    out.reads_all = true;
                }
                if args.len() == 1
                    && let ScalarIrKind::Row(rid) = args[0].kind
                {
                    match &cb.param {
                        QueryParamIr::Row(r) if *r == rid => {
                            out.single_fields.extend(callee.single_fields.iter().cloned());
                        }
                        QueryParamIr::Tuple(rs) if rs.len() == 2 => {
                            if rs[0] == rid {
                                out.pair_fields.0.extend(callee.single_fields.iter().cloned());
                            } else if rs[1] == rid {
                                out.pair_fields.1.extend(callee.single_fields.iter().cloned());
                            }
                        }
                        _ => {}
                    }
                    return;
                }
            }
            for a in args {
                collect_cb_fields(a, cb, locals, out);
            }
        }
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::InCapture { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => collect_cb_fields(expr, cb, locals, out),
        ScalarIrKind::Binary { left, right, .. } => {
            collect_cb_fields(left, cb, locals, out);
            collect_cb_fields(right, cb, locals, out);
        }
        ScalarIrKind::InList { expr, items } => {
            collect_cb_fields(expr, cb, locals, out);
            for it in items {
                collect_cb_fields(it, cb, locals, out);
            }
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_cb_fields(cond, cb, locals, out);
            collect_cb_fields(then_expr, cb, locals, out);
            collect_cb_fields(else_expr, cb, locals, out);
        }
        ScalarIrKind::HostCall { args, .. } => {
            for a in args {
                collect_cb_fields(a, cb, locals, out);
            }
        }
        ScalarIrKind::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_cb_fields(a, cb, locals, out);
            }
        }
        ScalarIrKind::RecordLit(items) => {
            for (_, e) in items {
                collect_cb_fields(e, cb, locals, out);
            }
        }
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            collect_cb_fields(base, cb, locals, out);
            for (_, e) in assigns {
                collect_cb_fields(e, cb, locals, out);
            }
        }
        ScalarIrKind::Literal(_) | ScalarIrKind::Capture(_) | ScalarIrKind::Param(_) => {}
    }
}

fn lvalue_root_local(lv: &LValueIr) -> Option<LocalId> {
    match lv {
        LValueIr::Local(id) => Some(*id),
        LValueIr::Field { base, .. } => lvalue_root_local(base),
        LValueIr::Deref(_) => None,
    }
}

fn merge_locals<'a>(
    dst: &mut HashMap<LocalId, AbsVal<'a>>,
    a: HashMap<LocalId, AbsVal<'a>>,
    mut b: HashMap<LocalId, AbsVal<'a>>,
) {
    dst.clear();
    for (k, va) in a {
        match b.remove(&k) {
            Some(vb) => {
                dst.insert(k, merge_val(va, vb));
            }
            None => {
                dst.insert(k, va);
            }
        }
    }
    for (k, vb) in b {
        dst.insert(k, vb);
    }
}

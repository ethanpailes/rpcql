use crate::diag::Diagnostic;
use rpcql_core::{
    BlockIr, BuiltinFn, Catalog, CompiledModule, EnumVariantInitIr, EnumVariantPatternIr, ExprIr,
    ExprIrKind, FnId, InsertSourceIr, JoinKind, LValueIr, Literal, LocalId, PatternIr, QueryCallbackIr, QueryParamIr, RelOpIr,
    RowId, ScalarIr, ScalarIrKind, ScriptFn, SetOpKind, Span, StmtIr, TableSchema, Type,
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
        errors: Vec::new(),
        current_span: Span::new(0, 0),
    };

    for q in &module.queries {
        analyzer.current_span = query_spans
            .get(q.name.as_str())
            .copied()
            .unwrap_or_else(|| Span::new(0, 0));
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

        analyzer.check_returned_val(&final_val, &q.name);
    }

    for m in &module.modifications {
        analyzer.current_span = query_spans
            .get(m.name.as_str())
            .copied()
            .unwrap_or_else(|| Span::new(0, 0));
        let mut locals = HashMap::new();
        let mut escaped = HashSet::new();
        let mut return_val: Option<AbsVal<'_>> = None;
        let _ = analyzer.eval_block(&m.body, &mut locals, &mut escaped, &mut return_val);
    }

    if !analyzer.errors.is_empty() {
        return Err(analyzer.errors);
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum RelOrigin {
    Base { table: String, filtered: bool },
    Derived,
}

impl RelOrigin {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (
                Self::Base {
                    table: a,
                    filtered: fa,
                },
                Self::Base {
                    table: b,
                    filtered: fb,
                },
            ) if a == b => Self::Base {
                table: a,
                filtered: fa && fb,
            },
            _ => Self::Derived,
        }
    }
}

type ColOrigins = BTreeSet<(String, String)>;

#[derive(Debug, Clone)]
struct RelInfo {
    cols: BTreeMap<String, ColOrigins>,
    shape: RelShape,
    origin: RelOrigin,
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
            origin: RelOrigin::Base {
                table: table.to_string(),
                filtered: false,
            },
        }
    }

    fn implicit_empty() -> Self {
        Self {
            cols: BTreeMap::new(),
            shape: RelShape::Implicit,
            origin: RelOrigin::Derived,
        }
    }

    fn merge(mut self, other: Self) -> Self {
        self.shape = self.shape.merge(other.shape);
        self.origin = self.origin.merge(other.origin);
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
    Mod {
        table: Option<String>,
        is_insert: bool,
        has_on_conflict: bool,
        has_returning: bool,
    },
    Callback(CallbackSummary<'a>),
    Fn(FnId),
    Tuple(Vec<AbsVal<'a>>),
    Struct(BTreeMap<String, AbsVal<'a>>),
    /// Container (e.g. `List`, `Enum`, or mixed `if`/`match`) holding zero or more staged relations.
    Composite(Vec<RelInfo>),
    Unknown,
    Other,
}

fn merge_val<'a>(a: AbsVal<'a>, b: AbsVal<'a>) -> AbsVal<'a> {
    match (a, b) {
        (AbsVal::Rel(x), AbsVal::Rel(y)) => AbsVal::Rel(x.merge(y)),
        (
            AbsVal::Mod {
                table: ta,
                is_insert: ia,
                has_on_conflict: ca,
                has_returning: ra,
            },
            AbsVal::Mod {
                table: tb,
                is_insert: ib,
                has_on_conflict: cb,
                has_returning: rb,
            },
        ) => AbsVal::Mod {
            table: if ta == tb { ta } else { None },
            is_insert: ia && ib,
            has_on_conflict: ca || cb,
            has_returning: ra || rb,
        },
        (AbsVal::Callback(x), AbsVal::Callback(y)) => AbsVal::Callback(x.merge(y)),
        (AbsVal::Tuple(xs), AbsVal::Tuple(ys)) if xs.len() == ys.len() => AbsVal::Tuple(
            xs.into_iter()
                .zip(ys)
                .map(|(x, y)| merge_val(x, y))
                .collect(),
        ),
        (AbsVal::Fn(f1), AbsVal::Fn(f2)) if f1 == f2 => AbsVal::Fn(f1),
        (AbsVal::Unknown, other) | (other, AbsVal::Unknown) => other,
        (AbsVal::Struct(mut a), AbsVal::Struct(b)) => {
            for (k, v) in b {
                match a.remove(&k) {
                    Some(prev) => {
                        a.insert(k, merge_val(prev, v));
                    }
                    None => {
                        a.insert(k, v);
                    }
                }
            }
            AbsVal::Struct(a)
        }
        (AbsVal::Rel(x), AbsVal::Other) | (AbsVal::Other, AbsVal::Rel(x)) => {
            AbsVal::Rel(RelInfo {
                cols: x.cols,
                shape: RelShape::Implicit,
                origin: RelOrigin::Derived,
            })
        }
        (x, y) if x.has_rels() || y.has_rels() => {
            let mut rels = Vec::new();
            x.collect_rels(&mut rels);
            y.collect_rels(&mut rels);
            AbsVal::Composite(rels)
        }
        _ => AbsVal::Other,
    }
}

impl<'a> AbsVal<'a> {
    fn has_rels(&self) -> bool {
        match self {
            AbsVal::Rel(_) => true,
            AbsVal::Tuple(ts) => ts.iter().any(AbsVal::has_rels),
            AbsVal::Struct(fs) => fs.values().any(AbsVal::has_rels),
            AbsVal::Composite(rs) => !rs.is_empty(),
            _ => false,
        }
    }

    fn collect_rels(&self, out: &mut Vec<RelInfo>) {
        match self {
            AbsVal::Rel(r) => out.push(r.clone()),
            AbsVal::Tuple(ts) => {
                for t in ts {
                    t.collect_rels(out);
                }
            }
            AbsVal::Struct(fs) => {
                for v in fs.values() {
                    v.collect_rels(out);
                }
            }
            AbsVal::Composite(rs) => out.extend(rs.iter().cloned()),
            _ => {}
        }
    }
}

struct Analyzer<'a> {
    catalog: &'a Catalog,
    fns: HashMap<FnId, &'a ScriptFn>,
    referenced: BTreeMap<String, BTreeSet<String>>,
    call_stack: HashSet<FnId>,
    errors: Vec<Diagnostic>,
    current_span: Span,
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

    fn check_returned_val(&mut self, val: &AbsVal<'a>, qname: &str) {
        let mut rels = Vec::new();
        val.collect_rels(&mut rels);
        for info in &rels {
            self.mark_all(info);
            if info.shape == RelShape::Implicit {
                let span = self.current_span;
                self.errors.push(
                    Diagnostic::error(
                        span,
                        format!(
                            "top-level query `{qname}` must explicitly project its output columns (e.g. via `.map(\\r -> {{ ... }})`) rather than returning an unprojected table scan"
                        ),
                    )
                    .with_note("unprojected table scans are allowed in intermediate expressions and helper `fn`s, but top-level queries (including relations inside structs, enums, tuples, or lists) must return a fixed, explicit column list"),
                );
            }
        }
    }

    fn mark_all_val(&mut self, val: &AbsVal<'a>) {
        let mut rels = Vec::new();
        val.collect_rels(&mut rels);
        for r in &rels {
            self.mark_all(r);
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
            ExprIrKind::Literal(Literal::Unknown) => AbsVal::Unknown,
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
                let mut rels = Vec::new();
                for it in items {
                    let v = self.eval_expr(it, locals, escaped, return_val);
                    v.collect_rels(&mut rels);
                }
                if rels.is_empty() {
                    AbsVal::Other
                } else {
                    AbsVal::Composite(rels)
                }
            }
            ExprIrKind::StructLit { fields, .. } | ExprIrKind::RecordLit(fields) => {
                let mut map = BTreeMap::new();
                for (name, e) in fields {
                    let v = self.eval_expr(e, locals, escaped, return_val);
                    if v.has_rels() {
                        map.insert(name.clone(), v);
                    }
                }
                if map.is_empty() {
                    AbsVal::Other
                } else {
                    AbsVal::Struct(map)
                }
            }
            ExprIrKind::EnumVariant { fields, .. } => {
                let mut rels = Vec::new();
                match fields {
                    EnumVariantInitIr::Unit => {}
                    EnumVariantInitIr::Tuple(es) => {
                        for e in es {
                            let v = self.eval_expr(e, locals, escaped, return_val);
                            v.collect_rels(&mut rels);
                        }
                    }
                    EnumVariantInitIr::Struct(fs) => {
                        for (_, e) in fs {
                            let v = self.eval_expr(e, locals, escaped, return_val);
                            v.collect_rels(&mut rels);
                        }
                    }
                }
                if rels.is_empty() {
                    AbsVal::Other
                } else {
                    AbsVal::Composite(rels)
                }
            }
            ExprIrKind::FieldAccess { base, field } => {
                let b = self.eval_expr(base, locals, escaped, return_val);
                if let AbsVal::Struct(mut map) = b {
                    map.remove(field).unwrap_or(AbsVal::Other)
                } else {
                    AbsVal::Other
                }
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
            ExprIrKind::Unary { expr: inner, .. }
            | ExprIrKind::Cast { expr: inner, .. } => {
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
                let preserves_rels = matches!(
                    callee.kind,
                    ExprIrKind::EnumTupleCtor { .. }
                        | ExprIrKind::Builtin(BuiltinFn::Append | BuiltinFn::Concat)
                );
                if preserves_rels && av.has_rels() {
                    let mut rels = Vec::new();
                    av.collect_rels(&mut rels);
                    AbsVal::Composite(rels)
                } else if matches!(expr.ty, Type::Rel(_) | Type::First(_) | Type::One(_)) {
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
            ExprIrKind::First(base)
            | ExprIrKind::One(base)
            | ExprIrKind::Lock { base, .. } => {
                self.eval_expr(base, locals, escaped, return_val)
            }
            ExprIrKind::Insert { base, source } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let table = match bv {
                    AbsVal::Rel(RelInfo {
                        origin: RelOrigin::Base { table, filtered: false },
                        ..
                    }) => Some(table),
                    _ => {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`insert` can only be called directly on an imported base table",
                        ));
                        None
                    }
                };
                let mut supplied = BTreeSet::new();
                match source {
                    InsertSourceIr::Values(cb) => {
                        let empty_rows = HashMap::new();
                        if let ScalarIrKind::RecordLit(items) = &cb.body.kind {
                            for (col, val) in items {
                                supplied.insert(col.clone());
                                self.mark_scalar(val, cb, &empty_rows, locals);
                            }
                        }
                    }
                    InsertSourceIr::Rel(rel_expr) => {
                        let rv = self.eval_expr(rel_expr, locals, escaped, return_val);
                        if let AbsVal::Rel(src) = rv {
                            if src.shape == RelShape::Implicit {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    "`insert(rel)` requires an explicitly projected source relation (e.g. via `.map(\\r -> { ... })`)",
                                ));
                            }
                            self.mark_all(&src);
                            supplied.extend(src.cols.keys().cloned());
                        }
                        if let Type::Rel(inner) = &rel_expr.ty
                            && let Type::Record(rec) = inner.as_ref()
                        {
                            supplied.extend(rec.fields.keys().cloned());
                        }
                    }
                    InsertSourceIr::List { expr, columns } => {
                        let _ = self.eval_expr(expr, locals, escaped, return_val);
                        for (col, _) in columns {
                            supplied.insert(col.clone());
                        }
                    }
                }
                if let Some(ref tbl_name) = table {
                    self.mark_table(tbl_name);
                    for col in &supplied {
                        self.referenced
                            .entry(tbl_name.clone())
                            .or_default()
                            .insert(col.clone());
                    }
                    if let Some(tbl) = self.catalog.get(tbl_name) {
                        for col in &supplied {
                            if tbl.is_generated(col) {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    format!(
                                        "cannot insert into generated column `{tbl_name}.{col}`"
                                    ),
                                ));
                            }
                        }
                        for col in tbl.columns.keys() {
                            if tbl.is_required_on_insert(col) && !supplied.contains(col) {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    format!(
                                        "`insert` into `{tbl_name}` is missing required column `{col}`"
                                    ),
                                ));
                            }
                        }
                    }
                }
                AbsVal::Mod {
                    table,
                    is_insert: true,
                    has_on_conflict: false,
                    has_returning: false,
                }
            }
            ExprIrKind::Update { base, updater } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let (base_rel, table) = match bv {
                    AbsVal::Rel(r) => {
                        let tbl = match &r.origin {
                            RelOrigin::Base { table, filtered: true } => Some(table.clone()),
                            RelOrigin::Base { table, filtered: false } => {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    format!(
                                        "`update` on `{table}` requires at least one `.filter(...)`, `.filter_join(...)`, or `.exclude_join(...)` (use `.filter(\\_ -> true)` to update all rows)"
                                    ),
                                ));
                                Some(table.clone())
                            }
                            RelOrigin::Derived => {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    "`update` can only target a single imported base table with only `.filter(...)` operations",
                                ));
                                None
                            }
                        };
                        (r, tbl)
                    }
                    _ => (RelInfo::implicit_empty(), None),
                };
                if let ExprIrKind::QueryCallback(cb) = &updater.kind {
                    if is_inline_empty_updater(&cb.body) {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`update` callback must assign at least one column",
                        ));
                    }
                }
                let uv = self.eval_expr(updater, locals, escaped, return_val);
                if let Some(ref tbl_name) = table {
                    self.mark_table(tbl_name);
                    if let AbsVal::Callback(cb_sum) = &uv
                        && let Some(lit) = cb_sum.literal
                    {
                        let rows = single_row_map(&lit.param, &base_rel);
                        self.check_and_mark_updater(&lit.body, lit, tbl_name, &rows, locals);
                    } else if let AbsVal::Callback(cb_sum) = &uv {
                        for f in &cb_sum.single_fields {
                            self.mark_field(&base_rel, f);
                        }
                    } else {
                        self.mark_all(&base_rel);
                    }
                }
                AbsVal::Mod {
                    table,
                    is_insert: false,
                    has_on_conflict: false,
                    has_returning: false,
                }
            }
            ExprIrKind::UpdateFrom {
                base,
                source,
                pred,
                updater,
            } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let (base_rel, table) = match bv {
                    AbsVal::Rel(r) => {
                        let tbl = match &r.origin {
                            RelOrigin::Base { table, .. } => Some(table.clone()),
                            RelOrigin::Derived => {
                                self.errors.push(Diagnostic::error(
                                    self.current_span,
                                    "`update_from_join` can only target a single imported base table (optionally filtered with `.filter`, `.filter_join`, or `.exclude_join`)",
                                ));
                                None
                            }
                        };
                        (r, tbl)
                    }
                    _ => (RelInfo::implicit_empty(), None),
                };
                let sv = self.eval_expr(source, locals, escaped, return_val);
                let src_rel = match sv {
                    AbsVal::Rel(r) => r,
                    _ => RelInfo::implicit_empty(),
                };
                let pv = self.eval_expr(pred, locals, escaped, return_val);
                self.apply_pair_pred(&base_rel, &src_rel, &pv, locals);
                if let ExprIrKind::QueryCallback(cb) = &updater.kind
                    && is_inline_empty_updater(&cb.body)
                {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "`update_from_join` callback must assign at least one column",
                    ));
                }
                let uv = self.eval_expr(updater, locals, escaped, return_val);
                if let Some(ref tbl_name) = table {
                    self.mark_table(tbl_name);
                    if let AbsVal::Callback(cb_sum) = &uv
                        && let Some(lit) = cb_sum.literal
                    {
                        let rows = pair_row_map(&lit.param, &base_rel, &src_rel);
                        self.check_and_mark_updater(&lit.body, lit, tbl_name, &rows, locals);
                    } else if let AbsVal::Callback(cb_sum) = &uv {
                        for f in &cb_sum.pair_fields.0 {
                            self.mark_field(&base_rel, f);
                        }
                        for f in &cb_sum.pair_fields.1 {
                            self.mark_field(&src_rel, f);
                        }
                    } else {
                        self.mark_all(&base_rel);
                        self.mark_all(&src_rel);
                    }
                }
                AbsVal::Mod {
                    table,
                    is_insert: false,
                    has_on_conflict: false,
                    has_returning: false,
                }
            }
            ExprIrKind::Delete { base } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let table = match bv {
                    AbsVal::Rel(r) => match &r.origin {
                        RelOrigin::Base { table, filtered: true } => Some(table.clone()),
                        RelOrigin::Base { table, filtered: false } => {
                            self.errors.push(Diagnostic::error(
                                self.current_span,
                                format!(
                                    "`delete` on `{table}` requires at least one `.filter(...)`, `.filter_join(...)`, or `.exclude_join(...)` (use `.filter(\\_ -> true)` to delete all rows)"
                                ),
                            ));
                            Some(table.clone())
                        }
                        RelOrigin::Derived => {
                            self.errors.push(Diagnostic::error(
                                self.current_span,
                                "`delete` can only target a single imported base table with only `.filter(...)` operations",
                            ));
                            None
                        }
                    },
                    _ => None,
                };
                if let Some(ref tbl_name) = table {
                    self.mark_table(tbl_name);
                }
                AbsVal::Mod {
                    table,
                    is_insert: false,
                    has_on_conflict: false,
                    has_returning: false,
                }
            }
            ExprIrKind::OnConflict {
                base,
                target,
                updater,
            } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let (table, is_insert, has_on_conflict, has_returning) = match bv {
                    AbsVal::Mod {
                        table,
                        is_insert,
                        has_on_conflict,
                        has_returning,
                    } => (table, is_insert, has_on_conflict, has_returning),
                    _ => (None, false, false, false),
                };
                if !is_insert {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "`on_conflict` can only be called on an `insert` modification",
                    ));
                }
                if has_on_conflict {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "cannot call `on_conflict` more than once on an `insert`",
                    ));
                }
                if has_returning {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "`on_conflict` must be called before `returning` on an `insert`",
                    ));
                }
                if let Some(ref tbl_name) = table {
                    self.mark_table(tbl_name);
                    for col in target {
                        self.referenced
                            .entry(tbl_name.clone())
                            .or_default()
                            .insert(col.clone());
                    }
                    if let Some(upd) = updater {
                        if let ExprIrKind::QueryCallback(cb) = &upd.kind
                            && is_inline_empty_updater(&cb.body)
                        {
                            self.errors.push(Diagnostic::error(
                                self.current_span,
                                "`on_conflict` callback must assign at least one column",
                            ));
                        }
                        let uv = self.eval_expr(upd, locals, escaped, return_val);
                        let tbl_rel = RelInfo::from_table(tbl_name, self.catalog);
                        if let AbsVal::Callback(cb_sum) = &uv
                            && let Some(lit) = cb_sum.literal
                        {
                            let rows = pair_row_map(&lit.param, &tbl_rel, &tbl_rel);
                            self.check_and_mark_updater(&lit.body, lit, tbl_name, &rows, locals);
                        } else if let AbsVal::Callback(cb_sum) = &uv {
                            for f in &cb_sum.pair_fields.0 {
                                self.mark_field(&tbl_rel, f);
                            }
                            for f in &cb_sum.pair_fields.1 {
                                self.mark_field(&tbl_rel, f);
                            }
                        } else {
                            self.mark_all(&tbl_rel);
                        }
                    }
                } else if let Some(upd) = updater {
                    let _ = self.eval_expr(upd, locals, escaped, return_val);
                }
                AbsVal::Mod {
                    table,
                    is_insert,
                    has_on_conflict: true,
                    has_returning,
                }
            }
            ExprIrKind::Returning { base, proj } => {
                let bv = self.eval_expr(base, locals, escaped, return_val);
                let (table, is_insert, has_on_conflict, already) = match bv {
                    AbsVal::Mod {
                        table,
                        is_insert,
                        has_on_conflict,
                        has_returning,
                    } => (table, is_insert, has_on_conflict, has_returning),
                    _ => (None, false, false, false),
                };
                if already {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "cannot call `returning` more than once on a modification",
                    ));
                }
                let pv = self.eval_expr(proj, locals, escaped, return_val);
                if let Some(ref tbl_name) = table {
                    let tbl_rel = RelInfo::from_table(tbl_name, self.catalog);
                    let out = self.apply_single_proj(&tbl_rel, &pv, locals);
                    self.mark_all(&out);
                    if out.shape == RelShape::Implicit {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`returning` must explicitly project its output columns (e.g. via `.returning(\\r -> { ... })`)",
                        ));
                    }
                } else {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        "`returning` requires a single statically known target table",
                    ));
                }
                AbsVal::Mod {
                    table,
                    is_insert,
                    has_on_conflict,
                    has_returning: true,
                }
            }
            ExprIrKind::ExecQuery { .. }
            | ExprIrKind::ExecModify { .. }
            | ExprIrKind::SeedTable { .. }
            | ExprIrKind::Assert { .. }
            | ExprIrKind::AssertErr { .. } => AbsVal::Other,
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
                let mut out = base;
                if let RelOrigin::Base { filtered, .. } = &mut out.origin {
                    *filtered = true;
                }
                out
            }
            RelOpIr::Sort { keys } => {
                for k in keys {
                    self.mark_field(&base, &k.field);
                }
                let mut out = base;
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Limit { count } | RelOpIr::Offset { count } => {
                let _ = self.eval_expr(count, locals, escaped, return_val);
                let mut out = base;
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Distinct => {
                self.mark_all(&base);
                let mut out = base;
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Map { proj } => {
                let pv = self.eval_expr(proj, locals, escaped, return_val);
                let mut out = self.apply_single_proj(&base, &pv, locals);
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::GroupBy { keys, proj } => {
                for k in keys {
                    self.mark_field(&base, k);
                }
                let cb = summarize_callback(proj, locals);
                let mut out = self.apply_single_proj(&base, &AbsVal::Callback(cb), locals);
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Aggregate { proj } => {
                let cb = summarize_callback(proj, locals);
                let mut out = self.apply_single_proj(&base, &AbsVal::Callback(cb), locals);
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Window {
                partition_by,
                order_by,
                proj,
                ..
            } => {
                for k in partition_by {
                    self.mark_field(&base, k);
                }
                for sk in order_by {
                    self.mark_field(&base, &sk.field);
                }
                let cb = summarize_callback(proj, locals);
                let mut out = self.apply_single_proj(&base, &AbsVal::Callback(cb), locals);
                out.origin = RelOrigin::Derived;
                out
            }
            RelOpIr::Join {
                kind,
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
                if matches!(kind, JoinKind::Filter | JoinKind::Exclude) {
                    let mut out = base;
                    if let RelOrigin::Base { filtered, .. } = &mut out.origin {
                        *filtered = true;
                    }
                    return out;
                }
                let mut out = if let Some(p) = proj {
                    let pv = self.eval_expr(p, locals, escaped, return_val);
                    self.apply_pair_proj(&base, &right_rel, &pv, locals)
                } else {
                    base.merge(right_rel)
                };
                out.origin = RelOrigin::Derived;
                out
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
                let mut out = base.merge(right_rel);
                out.origin = RelOrigin::Derived;
                out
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
                        origin: RelOrigin::Derived,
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
                        origin: RelOrigin::Derived,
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
                    origin: RelOrigin::Derived,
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
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. } => {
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
            ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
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

    fn check_and_mark_updater(
        &mut self,
        scalar: &'a ScalarIr,
        cb: &'a QueryCallbackIr,
        table: &str,
        rows: &HashMap<RowId, &RelInfo>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match &scalar.kind {
            ScalarIrKind::Row(_) => {}
            ScalarIrKind::RecordUpdate {
                base,
                assigns,
                removes,
                renames,
            } => {
                if !removes.is_empty() {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        format!(
                            "`update` cannot remove columns (found `-{}`)",
                            removes[0]
                        ),
                    ));
                }
                if let Some((from, to)) = renames.first() {
                    self.errors.push(Diagnostic::error(
                        self.current_span,
                        format!(
                            "`update` cannot rename columns (found `{from} => {to}`)"
                        ),
                    ));
                }
                for (col, expr) in assigns {
                    if let Some(tbl) = self.catalog.get(table)
                        && tbl.is_generated(col)
                    {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            format!("cannot update generated column `{table}.{col}`"),
                        ));
                    }
                    self.referenced
                        .entry(table.to_string())
                        .or_default()
                        .insert(col.clone());
                    self.mark_scalar(expr, cb, rows, locals);
                }
                self.check_and_mark_updater(base, cb, table, rows, locals);
            }
            ScalarIrKind::CallbackCall { capture, args } => {
                if let Some(cap) = cb.captures.iter().find(|c| c.index == *capture)
                    && let Some(AbsVal::Callback(callee)) = locals.get(&cap.local)
                    && let Some(lit) = callee.literal
                {
                    let fallback = RelInfo::implicit_empty();
                    let inner_rows = single_row_map(&lit.param, rows.values().next().copied().unwrap_or(&fallback));
                    self.check_and_mark_updater(&lit.body, lit, table, &inner_rows, locals);
                } else {
                    for arg in args {
                        if !matches!(arg.kind, ScalarIrKind::Row(_)) {
                            self.mark_scalar(arg, cb, rows, locals);
                        }
                    }
                }
            }
            ScalarIrKind::RecordLit(_) => {
                self.errors.push(Diagnostic::error(
                    self.current_span,
                    "`update` callback must return a record update `r { col: val }`, not a fresh record literal",
                ));
            }
            _ => {}
        }
    }
}

fn is_inline_empty_updater(scalar: &ScalarIr) -> bool {
    match &scalar.kind {
        ScalarIrKind::Row(_) => true,
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => {
            assigns.is_empty()
                && removes.is_empty()
                && renames.is_empty()
                && is_inline_empty_updater(base)
        }
        _ => false,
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
        | ScalarIrKind::Cast { expr, .. }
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
        ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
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

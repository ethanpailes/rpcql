use crate::diag::Diagnostic;
use rpcql_core::{
    BinOp, BlockIr, BuiltinFn, Catalog, CompiledModule, EnumVariantInitIr, EnumVariantPatternIr,
    ExprIr, ExprIrKind, FnId, InsertSourceIr, JoinKind, LValueIr, Literal, LocalId, PatternIr,
    QueryCallbackIr, QueryParamIr, RelOpIr, RowId, ScalarIr, ScalarIrKind, ScriptFn, SetOpKind,
    Span, StmtIr, TableSchema, Type,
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
        active_fns: HashMap::new(),
        active_lambdas: HashMap::new(),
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
        let mut seen = HashSet::new();
        analyzer
            .errors
            .retain(|d| seen.insert((d.span, d.message.clone())));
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Single literal callback when not merged across distinct branches/assignments.
    literal: Option<&'a QueryCallbackIr>,
    /// Snapshot of captured query callbacks keyed by `Capture.index`.
    captured_cbs: BTreeMap<u32, CallbackSummary<'a>>,
    /// Field names accessed on the 1st (or only) row parameter.
    single_fields: BTreeSet<String>,
    /// Field names accessed on `(left, right)` row parameters for 2-arg join callbacks.
    pair_fields: (BTreeSet<String>, BTreeSet<String>),
    /// Conservative flag set if a callback may inspect arbitrary/all columns (e.g. `Row`).
    reads_all: bool,
    /// True if the callback always constructs an explicit `RecordLit`.
    explicit_proj: bool,
}

impl PartialEq for CallbackSummary<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.literal.map(std::ptr::from_ref) == other.literal.map(std::ptr::from_ref)
            && self.captured_cbs == other.captured_cbs
            && self.single_fields == other.single_fields
            && self.pair_fields == other.pair_fields
            && self.reads_all == other.reads_all
            && self.explicit_proj == other.explicit_proj
    }
}

impl Eq for CallbackSummary<'_> {}

impl<'a> CallbackSummary<'a> {
    fn merge(mut self, other: Self) -> Self {
        let same_lit = match (self.literal, other.literal) {
            (Some(a), Some(b)) => std::ptr::eq(a, b),
            _ => false,
        };
        if !same_lit {
            self.literal = None;
            self.captured_cbs.clear();
        } else {
            for (k, v) in other.captured_cbs {
                match self.captured_cbs.remove(&k) {
                    Some(prev) => {
                        self.captured_cbs.insert(k, prev.merge(v));
                    }
                    None => {
                        self.captured_cbs.insert(k, v);
                    }
                }
            }
        }
        self.single_fields.extend(other.single_fields);
        self.pair_fields.0.extend(other.pair_fields.0);
        self.pair_fields.1.extend(other.pair_fields.1);
        self.reads_all |= other.reads_all;
        self.explicit_proj &= other.explicit_proj;
        self
    }

    fn lookup_capture<'b>(
        &'b self,
        cb: &QueryCallbackIr,
        capture: u32,
        locals: &'b HashMap<LocalId, AbsVal<'a>>,
    ) -> Option<&'b CallbackSummary<'a>> {
        if let Some(c) = self.captured_cbs.get(&capture) {
            return Some(c);
        }
        cb.captures
            .iter()
            .find(|c| c.index == capture)
            .and_then(|cap| match locals.get(&cap.local) {
                Some(AbsVal::Callback(s)) => Some(s),
                _ => None,
            })
    }
}

#[derive(Debug, Clone)]
struct ClosureAbs<'a> {
    param: &'a PatternIr,
    body: &'a ExprIr,
    env: BTreeMap<LocalId, AbsVal<'a>>,
}

impl PartialEq for ClosureAbs<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.param, other.param)
            && std::ptr::eq(self.body, other.body)
            && self.env == other.env
    }
}

impl Eq for ClosureAbs<'_> {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnumPayloadAbs<'a> {
    tuple: Vec<AbsVal<'a>>,
    fields: BTreeMap<String, AbsVal<'a>>,
}

impl<'a> EnumPayloadAbs<'a> {
    fn merge(mut self, other: Self) -> Self {
        let len = self.tuple.len().max(other.tuple.len());
        self.tuple.resize(len, AbsVal::Other);
        for (i, v) in other.tuple.into_iter().enumerate() {
            let prev = std::mem::replace(&mut self.tuple[i], AbsVal::Bottom);
            self.tuple[i] = merge_val(prev, v);
        }
        for (k, v) in other.fields {
            match self.fields.remove(&k) {
                Some(prev) => {
                    self.fields.insert(k, merge_val(prev, v));
                }
                None => {
                    self.fields.insert(k, v);
                }
            }
        }
        self
    }

    fn has_rels(&self) -> bool {
        self.tuple.iter().any(AbsVal::has_rels) || self.fields.values().any(AbsVal::has_rels)
    }

    fn collect_rels(&self, out: &mut Vec<RelInfo>) {
        for v in &self.tuple {
            v.collect_rels(out);
        }
        for v in self.fields.values() {
            v.collect_rels(out);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AbsVal<'a> {
    /// Unreachable / diverging control flow (identity element for `merge_val`).
    Bottom,
    Rel(RelInfo),
    Mod {
        table: Option<String>,
        is_insert: bool,
        has_on_conflict: bool,
        has_returning: bool,
    },
    Callback(CallbackSummary<'a>),
    Fn(FnId),
    Closures(Vec<ClosureAbs<'a>>),
    /// May-alias set of stack locals pointed to by a pointer expression (in the current frame).
    Ptr(BTreeSet<LocalId>),
    List(Box<AbsVal<'a>>),
    Tuple(Vec<AbsVal<'a>>),
    Struct(BTreeMap<String, AbsVal<'a>>),
    Enum(BTreeMap<String, EnumPayloadAbs<'a>>),
    /// Merged heterogeneous container holding zero or more staged relations.
    Composite(Vec<RelInfo>),
    Unknown,
    Other,
}

fn is_rel_like_type(ty: &Type) -> bool {
    matches!(ty, Type::Rel(_) | Type::First(_) | Type::One(_))
}

fn merge_closures<'a>(
    mut a: Vec<ClosureAbs<'a>>,
    b: Vec<ClosureAbs<'a>>,
) -> Vec<ClosureAbs<'a>> {
    for cb in b {
        if let Some(existing) = a
            .iter_mut()
            .find(|ca| std::ptr::eq(ca.param, cb.param) && std::ptr::eq(ca.body, cb.body))
        {
            for (k, v) in cb.env {
                match existing.env.remove(&k) {
                    Some(prev) => {
                        existing.env.insert(k, merge_val(prev, v));
                    }
                    None => {
                        existing.env.insert(k, v);
                    }
                }
            }
        } else {
            a.push(cb);
        }
    }
    a
}

fn merge_val<'a>(a: AbsVal<'a>, b: AbsVal<'a>) -> AbsVal<'a> {
    match (a, b) {
        (AbsVal::Bottom, x) | (x, AbsVal::Bottom) => x,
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
        (AbsVal::Closures(c1), AbsVal::Closures(c2)) => AbsVal::Closures(merge_closures(c1, c2)),
        (AbsVal::Ptr(mut p1), AbsVal::Ptr(p2)) => {
            p1.extend(p2);
            AbsVal::Ptr(p1)
        }
        (AbsVal::List(x), AbsVal::List(y)) => AbsVal::List(Box::new(merge_val(*x, *y))),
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
        (AbsVal::Enum(mut a), AbsVal::Enum(b)) => {
            for (k, v) in b {
                match a.remove(&k) {
                    Some(prev) => {
                        a.insert(k, prev.merge(v));
                    }
                    None => {
                        a.insert(k, v);
                    }
                }
            }
            AbsVal::Enum(a)
        }
        (AbsVal::Rel(x), AbsVal::Other) | (AbsVal::Other, AbsVal::Rel(x)) => {
            AbsVal::Rel(RelInfo {
                cols: x.cols,
                shape: RelShape::Implicit,
                origin: RelOrigin::Derived,
            })
        }
        (AbsVal::Composite(mut rs), other) | (other, AbsVal::Composite(mut rs)) => {
            other.collect_rels(&mut rs);
            let merged = merge_rel_list(rs);
            AbsVal::Composite(merged)
        }
        (x, y) if x.has_rels() || y.has_rels() => {
            let mut rels = Vec::new();
            x.collect_rels(&mut rels);
            y.collect_rels(&mut rels);
            AbsVal::Composite(merge_rel_list(rels))
        }
        _ => AbsVal::Other,
    }
}

fn merge_rel_list(rels: Vec<RelInfo>) -> Vec<RelInfo> {
    let mut out: Vec<RelInfo> = Vec::new();
    for r in rels {
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

impl<'a> AbsVal<'a> {
    fn has_rels(&self) -> bool {
        match self {
            AbsVal::Rel(_) => true,
            AbsVal::List(e) => e.has_rels(),
            AbsVal::Tuple(ts) => ts.iter().any(AbsVal::has_rels),
            AbsVal::Struct(fs) => fs.values().any(AbsVal::has_rels),
            AbsVal::Enum(vs) => vs.values().any(EnumPayloadAbs::has_rels),
            AbsVal::Composite(rs) => !rs.is_empty(),
            _ => false,
        }
    }

    fn collect_rels(&self, out: &mut Vec<RelInfo>) {
        match self {
            AbsVal::Rel(r) => out.push(r.clone()),
            AbsVal::List(e) => e.collect_rels(out),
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
            AbsVal::Enum(vs) => {
                for v in vs.values() {
                    v.collect_rels(out);
                }
            }
            AbsVal::Composite(rs) => out.extend(rs.iter().cloned()),
            _ => {}
        }
    }

    fn collect_ptrs(&self, out: &mut BTreeSet<LocalId>) {
        match self {
            AbsVal::Ptr(ps) => out.extend(ps.iter().copied()),
            AbsVal::List(e) => e.collect_ptrs(out),
            AbsVal::Tuple(ts) => {
                for t in ts {
                    t.collect_ptrs(out);
                }
            }
            AbsVal::Struct(fs) => {
                for v in fs.values() {
                    v.collect_ptrs(out);
                }
            }
            AbsVal::Enum(vs) => {
                for v in vs.values() {
                    for t in &v.tuple {
                        t.collect_ptrs(out);
                    }
                    for f in v.fields.values() {
                        f.collect_ptrs(out);
                    }
                }
            }
            _ => {}
        }
    }
}

struct ActiveCall<'a> {
    arg: AbsVal<'a>,
    ret: AbsVal<'a>,
    reentered: bool,
}

struct Analyzer<'a> {
    catalog: &'a Catalog,
    fns: HashMap<FnId, &'a ScriptFn>,
    referenced: BTreeMap<String, BTreeSet<String>>,
    active_fns: HashMap<FnId, ActiveCall<'a>>,
    active_lambdas: HashMap<*const ExprIr, ActiveCall<'a>>,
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
                if let AbsVal::Struct(mut map) = val {
                    for (name, p) in fields {
                        let fv = map.remove(name).unwrap_or(AbsVal::Other);
                        self.bind_pattern(p, fv, locals);
                    }
                    return;
                }
                for (_, p) in fields {
                    self.bind_pattern(p, AbsVal::Other, locals);
                }
            }
            PatternIr::EnumVariant { variant, kind, .. } => {
                let payload = match val {
                    AbsVal::Enum(mut map) => map.remove(variant),
                    _ => None,
                };
                match kind {
                    EnumVariantPatternIr::Unit => {}
                    EnumVariantPatternIr::Tuple(ps) => {
                        let mut tuple = payload.map(|p| p.tuple).unwrap_or_default();
                        for (i, p) in ps.iter().enumerate() {
                            let fv = tuple.get_mut(i).map(|v| std::mem::replace(v, AbsVal::Other)).unwrap_or(AbsVal::Other);
                            self.bind_pattern(p, fv, locals);
                        }
                    }
                    EnumVariantPatternIr::Struct(fs) => {
                        let mut fields = payload.map(|p| p.fields).unwrap_or_default();
                        for (name, p) in fs {
                            let fv = fields.remove(name).unwrap_or(AbsVal::Other);
                            self.bind_pattern(p, fv, locals);
                        }
                    }
                }
            }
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
            if self.eval_stmt(stmt, locals, escaped, return_val) {
                return Some(AbsVal::Bottom);
            }
        }
        block
            .tail
            .as_ref()
            .map(|t| self.eval_expr(t, locals, escaped, return_val))
    }

    /// Returns `true` if `stmt` unconditionally diverges (return/break/continue).
    fn eval_stmt(
        &mut self,
        stmt: &'a StmtIr,
        locals: &mut HashMap<LocalId, AbsVal<'a>>,
        escaped: &mut HashSet<LocalId>,
        return_val: &mut Option<AbsVal<'a>>,
    ) -> bool {
        match stmt {
            StmtIr::Let { pattern, value } => {
                let v = self.eval_expr(value, locals, escaped, return_val);
                if v == AbsVal::Bottom {
                    return true;
                }
                self.bind_pattern(pattern, v, locals);
                false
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
                false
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
                    LValueIr::Deref(inner) => {
                        self.mark_all_val(&v);
                        let ptr_val = eval_lvalue_read(inner, locals);
                        let mut targets = BTreeSet::new();
                        ptr_val.collect_ptrs(&mut targets);
                        if !targets.is_empty() {
                            for tid in targets {
                                if let Some(prev) = locals.remove(&tid) {
                                    locals.insert(tid, merge_val(prev, v.clone()));
                                }
                            }
                        } else {
                            // Unknown pointer target: weak-update every escaped local of matching kind.
                            let escaped_ids: Vec<LocalId> = escaped.iter().copied().collect();
                            for eid in escaped_ids {
                                if let Some(prev) = locals.remove(&eid) {
                                    let updated = match (&prev, &v) {
                                        (AbsVal::Rel(_), AbsVal::Rel(_))
                                        | (AbsVal::Callback(_), AbsVal::Callback(_))
                                        | (AbsVal::Mod { .. }, AbsVal::Mod { .. })
                                        | (AbsVal::Closures(_), AbsVal::Closures(_)) => {
                                            merge_val(prev, v.clone())
                                        }
                                        _ => prev,
                                    };
                                    locals.insert(eid, updated);
                                }
                            }
                        }
                    }
                    LValueIr::Field { base, .. } => {
                        self.mark_all_val(&v);
                        if let Some(root) = lvalue_root_local(base)
                            && let Some(prev) = locals.remove(&root)
                        {
                            locals.insert(root, merge_val(prev, AbsVal::Other));
                        }
                    }
                }
                false
            }
            StmtIr::Return(expr) => {
                if let Some(e) = expr {
                    let v = self.eval_expr(e, locals, escaped, return_val);
                    *return_val = Some(match return_val.take() {
                        Some(prev) => merge_val(prev, v),
                        None => v,
                    });
                }
                true
            }
            StmtIr::Break | StmtIr::Continue => true,
            StmtIr::Expr(e) => self.eval_expr(e, locals, escaped, return_val) == AbsVal::Bottom,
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
                if val == AbsVal::Other && is_rel_like_type(&expr.ty) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    val
                }
            }
            ExprIrKind::TupleLit(items) => AbsVal::Tuple(
                items
                    .iter()
                    .map(|it| self.eval_expr(it, locals, escaped, return_val))
                    .collect(),
            ),
            ExprIrKind::ListLit(items) => {
                let mut elem = AbsVal::Bottom;
                for it in items {
                    let v = self.eval_expr(it, locals, escaped, return_val);
                    elem = merge_val(elem, v);
                }
                AbsVal::List(Box::new(elem))
            }
            ExprIrKind::StructLit { fields, .. } | ExprIrKind::RecordLit(fields) => {
                let mut map = BTreeMap::new();
                for (name, e) in fields {
                    let v = self.eval_expr(e, locals, escaped, return_val);
                    if v != AbsVal::Other {
                        map.insert(name.clone(), v);
                    }
                }
                if map.is_empty() {
                    AbsVal::Other
                } else {
                    AbsVal::Struct(map)
                }
            }
            ExprIrKind::EnumVariant {
                variant, fields, ..
            } => {
                let payload = match fields {
                    EnumVariantInitIr::Unit => EnumPayloadAbs {
                        tuple: Vec::new(),
                        fields: BTreeMap::new(),
                    },
                    EnumVariantInitIr::Tuple(es) => EnumPayloadAbs {
                        tuple: es
                            .iter()
                            .map(|e| self.eval_expr(e, locals, escaped, return_val))
                            .collect(),
                        fields: BTreeMap::new(),
                    },
                    EnumVariantInitIr::Struct(fs) => {
                        let mut map = BTreeMap::new();
                        for (k, e) in fs {
                            map.insert(k.clone(), self.eval_expr(e, locals, escaped, return_val));
                        }
                        EnumPayloadAbs {
                            tuple: Vec::new(),
                            fields: map,
                        }
                    }
                };
                if payload.tuple.iter().all(|v| *v == AbsVal::Other)
                    && payload.fields.values().all(|v| *v == AbsVal::Other)
                {
                    AbsVal::Other
                } else {
                    let mut map = BTreeMap::new();
                    map.insert(variant.clone(), payload);
                    AbsVal::Enum(map)
                }
            }
            ExprIrKind::FieldAccess { base, field } => {
                let b = self.eval_expr(base, locals, escaped, return_val);
                let out = if let AbsVal::Struct(mut map) = b {
                    map.remove(field).unwrap_or(AbsVal::Other)
                } else {
                    AbsVal::Other
                };
                if out == AbsVal::Other && is_rel_like_type(&expr.ty) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    out
                }
            }
            ExprIrKind::TupleAccess { base, index } => {
                let b = self.eval_expr(base, locals, escaped, return_val);
                let out = if let AbsVal::Tuple(mut ts) = b
                    && *index < ts.len()
                {
                    ts.swap_remove(*index)
                } else {
                    AbsVal::Other
                };
                if out == AbsVal::Other && is_rel_like_type(&expr.ty) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    out
                }
            }
            ExprIrKind::Unary { expr: inner, .. }
            | ExprIrKind::Cast { expr: inner, .. } => {
                let _ = self.eval_expr(inner, locals, escaped, return_val);
                AbsVal::Other
            }
            ExprIrKind::Binary { op, left, right } => {
                let lv = self.eval_expr(left, locals, escaped, return_val);
                let rv = self.eval_expr(right, locals, escaped, return_val);
                if matches!(op, BinOp::Coalesce) {
                    merge_val(lv, rv)
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::AddrOfPlace(lv) => {
                if let Some(root) = lvalue_root_local(lv) {
                    escaped.insert(root);
                    if let Some(v) = locals.get(&root).cloned() {
                        self.mark_all_val(&v);
                    }
                    let mut set = BTreeSet::new();
                    set.insert(root);
                    AbsVal::Ptr(set)
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::AddrOfValue(inner) => {
                let v = self.eval_expr(inner, locals, escaped, return_val);
                self.mark_all_val(&v);
                AbsVal::Other
            }
            ExprIrKind::Deref(inner) => {
                let pv = self.eval_expr(inner, locals, escaped, return_val);
                let mut targets = BTreeSet::new();
                pv.collect_ptrs(&mut targets);
                if !targets.is_empty() {
                    let mut merged = AbsVal::Bottom;
                    for tid in targets {
                        let v = locals.get(&tid).cloned().unwrap_or(AbsVal::Other);
                        merged = merge_val(merged, v);
                    }
                    if let AbsVal::Rel(mut r) = merged {
                        r.shape = RelShape::Implicit;
                        return AbsVal::Rel(r);
                    }
                    return merged;
                }
                if is_rel_like_type(&expr.ty) {
                    AbsVal::Rel(RelInfo::implicit_empty())
                } else {
                    AbsVal::Other
                }
            }
            ExprIrKind::QueryCallback(cb) => AbsVal::Callback(summarize_callback(cb, locals)),
            ExprIrKind::Lambda {
                param,
                body,
                captures,
                ..
            } => {
                let mut env = BTreeMap::new();
                for cid in captures {
                    if let Some(v) = locals.get(cid)
                        && *v != AbsVal::Other
                    {
                        env.insert(*cid, v.clone());
                    }
                }
                AbsVal::Closures(vec![ClosureAbs { param, body, env }])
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
                let then_div = tv == Some(AbsVal::Bottom);
                let else_div = ev == Some(AbsVal::Bottom);
                match (then_div, else_div) {
                    (true, false) => *locals = else_locals,
                    (false, true) => *locals = then_locals,
                    _ => merge_locals(locals, then_locals, else_locals),
                }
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
                let then_div = tv == Some(AbsVal::Bottom);
                let else_div = ev == Some(AbsVal::Bottom);
                match (then_div, else_div) {
                    (true, false) => *locals = else_locals,
                    (false, true) => *locals = then_locals,
                    _ => merge_locals(locals, then_locals, else_locals),
                }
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
                let before = locals.clone();
                let err_base = self.errors.len();
                let mut cur = locals.clone();
                for _ in 0..32 {
                    self.errors.truncate(err_base);
                    let mut iter_locals = cur.clone();
                    let _ = self.eval_expr(cond, &mut iter_locals, escaped, return_val);
                    let _ = self.eval_block(body, &mut iter_locals, escaped, return_val);
                    let mut next = HashMap::new();
                    merge_locals(&mut next, before.clone(), iter_locals);
                    if next == cur {
                        break;
                    }
                    cur = next;
                }
                *locals = cur;
                AbsVal::Other
            }
            ExprIrKind::For {
                pattern,
                iter,
                body,
            } => {
                let iv = self.eval_expr(iter, locals, escaped, return_val);
                let elem_val = match iv {
                    AbsVal::List(e) => *e,
                    AbsVal::Composite(rels) => {
                        let mut acc = AbsVal::Bottom;
                        for r in rels {
                            acc = merge_val(acc, AbsVal::Rel(r));
                        }
                        if acc == AbsVal::Bottom {
                            AbsVal::Other
                        } else {
                            acc
                        }
                    }
                    AbsVal::Other => AbsVal::Other,
                    _ => AbsVal::Other,
                };
                if elem_val == AbsVal::Bottom {
                    return AbsVal::Other;
                }
                let before = locals.clone();
                let err_base = self.errors.len();
                let mut cur = locals.clone();
                for _ in 0..32 {
                    self.errors.truncate(err_base);
                    let mut iter_locals = cur.clone();
                    self.bind_pattern(pattern, elem_val.clone(), &mut iter_locals);
                    let _ = self.eval_block(body, &mut iter_locals, escaped, return_val);
                    let mut next = HashMap::new();
                    merge_locals(&mut next, before.clone(), iter_locals);
                    if next == cur {
                        break;
                    }
                    cur = next;
                }
                *locals = cur;
                AbsVal::Other
            }
            ExprIrKind::Call { callee, arg } => {
                let cv = self.eval_expr(callee, locals, escaped, return_val);
                let av = self.eval_expr(arg, locals, escaped, return_val);
                if let AbsVal::Fn(fid) = cv {
                    // Pointer arguments refer to the caller's LocalId namespace; taint them
                    // conservatively since the callee may mutate through them.
                    let mut passed_ptrs = BTreeSet::new();
                    av.collect_ptrs(&mut passed_ptrs);
                    for pid in passed_ptrs {
                        if let Some(prev) = locals.remove(&pid) {
                            locals.insert(pid, taint_escaped_val(prev));
                        }
                    }
                    return self.eval_fn_call(fid, strip_ptrs(av));
                }
                if let AbsVal::Closures(cls) = cv {
                    let mut passed_ptrs = BTreeSet::new();
                    av.collect_ptrs(&mut passed_ptrs);
                    for pid in passed_ptrs {
                        if let Some(prev) = locals.remove(&pid) {
                            locals.insert(pid, taint_escaped_val(prev));
                        }
                    }
                    let mut out = AbsVal::Bottom;
                    for cl in cls {
                        let r = self.eval_closure_call(cl, av.clone());
                        out = merge_val(out, r);
                    }
                    return if out == AbsVal::Bottom {
                        AbsVal::Other
                    } else {
                        out
                    };
                }
                self.mark_all_val(&av);
                match &callee.kind {
                    ExprIrKind::EnumTupleCtor { variant, .. } => {
                        let tuple = match av {
                            AbsVal::Tuple(ts) => ts,
                            other => vec![other],
                        };
                        if tuple.iter().all(|v| *v == AbsVal::Other) {
                            AbsVal::Other
                        } else {
                            let mut map = BTreeMap::new();
                            map.insert(
                                variant.clone(),
                                EnumPayloadAbs {
                                    tuple,
                                    fields: BTreeMap::new(),
                                },
                            );
                            AbsVal::Enum(map)
                        }
                    }
                    ExprIrKind::Builtin(BuiltinFn::Append) => {
                        if let AbsVal::Tuple(mut ts) = av
                            && ts.len() == 2
                        {
                            let item = ts.pop().unwrap();
                            let list = ts.pop().unwrap();
                            let prev = match list {
                                AbsVal::List(e) => *e,
                                other => other,
                            };
                            AbsVal::List(Box::new(merge_val(prev, item)))
                        } else {
                            AbsVal::Other
                        }
                    }
                    ExprIrKind::Builtin(BuiltinFn::Concat) => {
                        if let AbsVal::Tuple(mut ts) = av
                            && ts.len() == 2
                        {
                            let r = match ts.pop().unwrap() {
                                AbsVal::List(e) => *e,
                                other => other,
                            };
                            let l = match ts.pop().unwrap() {
                                AbsVal::List(e) => *e,
                                other => other,
                            };
                            AbsVal::List(Box::new(merge_val(l, r)))
                        } else {
                            AbsVal::Other
                        }
                    }
                    _ if is_rel_like_type(&expr.ty) => AbsVal::Rel(RelInfo::implicit_empty()),
                    _ => AbsVal::Other,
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
                    AbsVal::Bottom => None,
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
                        let empty_sum = summarize_callback(cb, locals);
                        if let ScalarIrKind::RecordLit(items) = &cb.body.kind {
                            for (col, val) in items {
                                supplied.insert(col.clone());
                                self.mark_scalar(val, cb, &empty_sum, &empty_rows, locals);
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
                    InsertSourceIr::Struct { expr, columns }
                    | InsertSourceIr::List { expr, columns } => {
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
                    AbsVal::Bottom => (RelInfo::implicit_empty(), None),
                    _ => {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`update` can only target a filtered imported base table",
                        ));
                        (RelInfo::implicit_empty(), None)
                    }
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
                        let expected_base = match &lit.param {
                            QueryParamIr::Row(r) => Some(ExpectedBase::Row(*r)),
                            _ => None,
                        };
                        self.check_and_mark_updater(
                            &lit.body,
                            lit,
                            cb_sum,
                            tbl_name,
                            expected_base,
                            &rows,
                            locals,
                        );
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
                    AbsVal::Bottom => (RelInfo::implicit_empty(), None),
                    _ => {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`update_from_join` can only target a single imported base table",
                        ));
                        (RelInfo::implicit_empty(), None)
                    }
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
                        let expected_base = match &lit.param {
                            QueryParamIr::Tuple(rs) if rs.len() == 2 => {
                                Some(ExpectedBase::Row(rs[0]))
                            }
                            QueryParamIr::Row(r) => Some(ExpectedBase::TupleElem(*r, 0)),
                            _ => None,
                        };
                        self.check_and_mark_updater(
                            &lit.body,
                            lit,
                            cb_sum,
                            tbl_name,
                            expected_base,
                            &rows,
                            locals,
                        );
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
                    AbsVal::Bottom => None,
                    _ => {
                        self.errors.push(Diagnostic::error(
                            self.current_span,
                            "`delete` can only target a filtered imported base table",
                        ));
                        None
                    }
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
                            let expected_base = match &lit.param {
                                QueryParamIr::Tuple(rs) if rs.len() == 2 => {
                                    Some(ExpectedBase::Row(rs[0]))
                                }
                                QueryParamIr::Row(r) => Some(ExpectedBase::TupleElem(*r, 0)),
                                _ => None,
                            };
                            self.check_and_mark_updater(
                                &lit.body,
                                lit,
                                cb_sum,
                                tbl_name,
                                expected_base,
                                &rows,
                                locals,
                            );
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
            ExprIrKind::ModNoop => AbsVal::Mod {
                table: None,
                is_insert: false,
                has_on_conflict: false,
                has_returning: false,
            },
            ExprIrKind::ExecQuery { .. }
            | ExprIrKind::ExecModify { .. }
            | ExprIrKind::SeedTable { .. }
            | ExprIrKind::Assert { .. }
            | ExprIrKind::AssertErr { .. } => AbsVal::Other,
        }
    }

    fn eval_fn_call(&mut self, fid: FnId, av: AbsVal<'a>) -> AbsVal<'a> {
        if let Some(active) = self.active_fns.get_mut(&fid) {
            let prev_arg = std::mem::replace(&mut active.arg, AbsVal::Bottom);
            active.arg = merge_val(prev_arg, av);
            active.reentered = true;
            return active.ret.clone();
        }
        let Some(func) = self.fns.get(&fid).copied() else {
            self.mark_all_val(&av);
            return AbsVal::Other;
        };
        let mut cur_arg = av;
        let mut cur_ret = AbsVal::Bottom;
        let err_base = self.errors.len();
        for _ in 0..16 {
            self.errors.truncate(err_base);
            self.active_fns.insert(
                fid,
                ActiveCall {
                    arg: cur_arg.clone(),
                    ret: cur_ret.clone(),
                    reentered: false,
                },
            );
            let mut fn_locals = HashMap::new();
            let mut fn_escaped = HashSet::new();
            let mut fn_ret = None;
            self.bind_pattern(&func.param, cur_arg.clone(), &mut fn_locals);
            let tail = self.eval_block(&func.body, &mut fn_locals, &mut fn_escaped, &mut fn_ret);
            let active = self.active_fns.remove(&fid).unwrap();
            let iter_ret = match (fn_ret, tail) {
                (Some(r), Some(t)) => merge_val(r, t),
                (Some(r), None) => r,
                (None, Some(t)) => t,
                (None, None) => AbsVal::Other,
            };
            let next_ret = merge_val(cur_ret.clone(), iter_ret);
            if !active.reentered || (active.arg == cur_arg && next_ret == cur_ret) {
                return if next_ret == AbsVal::Bottom {
                    AbsVal::Other
                } else {
                    next_ret
                };
            }
            cur_arg = active.arg;
            cur_ret = next_ret;
        }
        cur_ret
    }

    fn eval_closure_call(&mut self, cl: ClosureAbs<'a>, av: AbsVal<'a>) -> AbsVal<'a> {
        let key = std::ptr::from_ref(cl.body);
        if let Some(active) = self.active_lambdas.get_mut(&key) {
            let prev_arg = std::mem::replace(&mut active.arg, AbsVal::Bottom);
            active.arg = merge_val(prev_arg, av);
            active.reentered = true;
            return active.ret.clone();
        }
        let mut cur_arg = av;
        let mut cur_ret = AbsVal::Bottom;
        let err_base = self.errors.len();
        for _ in 0..16 {
            self.errors.truncate(err_base);
            self.active_lambdas.insert(
                key,
                ActiveCall {
                    arg: cur_arg.clone(),
                    ret: cur_ret.clone(),
                    reentered: false,
                },
            );
            let mut fn_locals: HashMap<LocalId, AbsVal<'a>> =
                cl.env.iter().map(|(k, v)| (*k, v.clone())).collect();
            let mut fn_escaped = HashSet::new();
            let mut fn_ret = None;
            self.bind_pattern(cl.param, cur_arg.clone(), &mut fn_locals);
            let tail = self.eval_expr(cl.body, &mut fn_locals, &mut fn_escaped, &mut fn_ret);
            let active = self.active_lambdas.remove(&key).unwrap();
            let iter_ret = match fn_ret {
                Some(r) => merge_val(r, tail),
                None => tail,
            };
            let next_ret = merge_val(cur_ret.clone(), iter_ret);
            if !active.reentered || (active.arg == cur_arg && next_ret == cur_ret) {
                return next_ret;
            }
            cur_arg = active.arg;
            cur_ret = next_ret;
        }
        cur_ret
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
                    self.mark_scalar(&lit.body, lit, cb, &rows, locals);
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
                    self.mark_scalar(&lit.body, lit, cb, &rows, locals);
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
                    self.eval_proj_scalar(&lit.body, lit, cb, &rows, locals)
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
                    self.eval_proj_scalar(&lit.body, lit, cb, &rows, locals)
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
        cb_sum: &CallbackSummary<'a>,
        rows: &HashMap<RowId, RowBinding<'_>>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) -> RelInfo {
        match &s.kind {
            ScalarIrKind::RecordLit(items) => {
                let mut cols = BTreeMap::new();
                for (name, expr) in items {
                    self.mark_scalar(expr, cb, cb_sum, rows, locals);
                    let origins = scalar_field_origins(expr, rows);
                    cols.insert(name.clone(), origins);
                }
                RelInfo {
                    cols,
                    shape: RelShape::Explicit,
                    origin: RelOrigin::Derived,
                }
            }
            ScalarIrKind::Row(_) | ScalarIrKind::TupleIndex { .. } => {
                match resolve_scalar_binding(s, rows) {
                    Some(RowBinding::Single(r)) => r.clone(),
                    _ => RelInfo::implicit_empty(),
                }
            }
            ScalarIrKind::RecordUpdate {
                base,
                assigns,
                removes,
                renames,
            } => {
                let mut info = self.eval_proj_scalar(base, cb, cb_sum, rows, locals);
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
                    self.mark_scalar(expr, cb, cb_sum, rows, locals);
                    let origins = scalar_field_origins(expr, rows);
                    info.cols.insert(k.clone(), origins);
                }
                info
            }
            ScalarIrKind::CallbackCall { capture, args } => {
                if let Some(callee) = cb_sum.lookup_capture(cb, *capture, locals) {
                    if args.len() == 1 {
                        match resolve_scalar_binding(&args[0], rows) {
                            Some(RowBinding::Single(r)) => {
                                if let Some(lit) = callee.literal {
                                    let inner_rows = single_row_map(&lit.param, r);
                                    return self.eval_proj_scalar(
                                        &lit.body,
                                        lit,
                                        callee,
                                        &inner_rows,
                                        locals,
                                    );
                                }
                                if callee.reads_all {
                                    self.mark_all(r);
                                } else {
                                    for f in &callee.single_fields {
                                        self.mark_field(r, f);
                                    }
                                }
                                return RelInfo {
                                    cols: BTreeMap::new(),
                                    shape: if callee.explicit_proj {
                                        RelShape::Explicit
                                    } else {
                                        RelShape::Implicit
                                    },
                                    origin: RelOrigin::Derived,
                                };
                            }
                            Some(RowBinding::Pair(lr, rr_info)) => {
                                if let Some(lit) = callee.literal {
                                    let inner_rows = pair_row_map(&lit.param, lr, rr_info);
                                    return self.eval_proj_scalar(
                                        &lit.body,
                                        lit,
                                        callee,
                                        &inner_rows,
                                        locals,
                                    );
                                }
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
                                return RelInfo {
                                    cols: BTreeMap::new(),
                                    shape: if callee.explicit_proj {
                                        RelShape::Explicit
                                    } else {
                                        RelShape::Implicit
                                    },
                                    origin: RelOrigin::Derived,
                                };
                            }
                            None => {}
                        }
                    }
                    if args.len() == 2
                        && let (Some(RowBinding::Single(lr)), Some(RowBinding::Single(rr_info))) = (
                            resolve_scalar_binding(&args[0], rows),
                            resolve_scalar_binding(&args[1], rows),
                        )
                    {
                        if let Some(lit) = callee.literal {
                            let inner_rows = pair_row_map(&lit.param, lr, rr_info);
                            return self.eval_proj_scalar(&lit.body, lit, callee, &inner_rows, locals);
                        }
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
                        return RelInfo {
                            cols: BTreeMap::new(),
                            shape: if callee.explicit_proj {
                                RelShape::Explicit
                            } else {
                                RelShape::Implicit
                            },
                            origin: RelOrigin::Derived,
                        };
                    }
                }
                self.mark_scalar(s, cb, cb_sum, rows, locals);
                RelInfo::implicit_empty()
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.mark_scalar(cond, cb, cb_sum, rows, locals);
                let t = self.eval_proj_scalar(then_expr, cb, cb_sum, rows, locals);
                let e = self.eval_proj_scalar(else_expr, cb, cb_sum, rows, locals);
                t.merge(e)
            }
            _ => {
                self.mark_scalar(s, cb, cb_sum, rows, locals);
                RelInfo::implicit_empty()
            }
        }
    }

    fn mark_scalar(
        &mut self,
        s: &ScalarIr,
        cb: &QueryCallbackIr,
        cb_sum: &CallbackSummary<'a>,
        rows: &HashMap<RowId, RowBinding<'_>>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match &s.kind {
            ScalarIrKind::Col { row, field } => {
                if let Some(RowBinding::Single(r)) = rows.get(row) {
                    self.mark_field(r, field);
                }
            }
            ScalarIrKind::Field { expr, field } => {
                if let Some(RowBinding::Single(r)) = resolve_scalar_binding(expr, rows) {
                    self.mark_field(r, field);
                } else {
                    self.mark_scalar(expr, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::Row(rid) => match rows.get(rid) {
                Some(RowBinding::Single(r)) => self.mark_all(r),
                Some(RowBinding::Pair(l, r)) => {
                    self.mark_all(l);
                    self.mark_all(r);
                }
                None => {}
            },
            ScalarIrKind::Tuple(elems) => {
                for e in elems {
                    self.mark_scalar(e, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::TupleIndex { expr, .. } => {
                if let Some(RowBinding::Single(r)) = resolve_scalar_binding(s, rows) {
                    self.mark_all(r);
                } else {
                    self.mark_scalar(expr, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::Literal(_) | ScalarIrKind::Capture(_) | ScalarIrKind::Param(_) => {}
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. } => {
                self.mark_scalar(expr, cb, cb_sum, rows, locals);
            }
            ScalarIrKind::Binary { left, right, .. } => {
                self.mark_scalar(left, cb, cb_sum, rows, locals);
                self.mark_scalar(right, cb, cb_sum, rows, locals);
            }
            ScalarIrKind::InList { expr, items } => {
                self.mark_scalar(expr, cb, cb_sum, rows, locals);
                for it in items {
                    self.mark_scalar(it, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::InCapture { expr, .. } | ScalarIrKind::InParam { expr, .. } => {
                self.mark_scalar(expr, cb, cb_sum, rows, locals);
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.mark_scalar(cond, cb, cb_sum, rows, locals);
                self.mark_scalar(then_expr, cb, cb_sum, rows, locals);
                self.mark_scalar(else_expr, cb, cb_sum, rows, locals);
            }
            ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
                for a in args {
                    self.mark_scalar(a, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::Agg { arg, .. } => {
                if let Some(a) = arg {
                    self.mark_scalar(a, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::CallbackCall { capture, args } => {
                if let Some(callee) = cb_sum.lookup_capture(cb, *capture, locals) {
                    if args.len() == 1 {
                        match resolve_scalar_binding(&args[0], rows) {
                            Some(RowBinding::Single(r)) => {
                                if callee.reads_all {
                                    self.mark_all(r);
                                } else {
                                    for f in &callee.single_fields {
                                        self.mark_field(r, f);
                                    }
                                }
                                return;
                            }
                            Some(RowBinding::Pair(lr, rr_info)) => {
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
                            None => {}
                        }
                    }
                    if args.len() == 2
                        && let (Some(RowBinding::Single(lr)), Some(RowBinding::Single(rr_info))) = (
                            resolve_scalar_binding(&args[0], rows),
                            resolve_scalar_binding(&args[1], rows),
                        )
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
                    self.mark_scalar(a, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::RecordLit(items) => {
                for (_, e) in items {
                    self.mark_scalar(e, cb, cb_sum, rows, locals);
                }
            }
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                self.mark_scalar(base, cb, cb_sum, rows, locals);
                for (_, e) in assigns {
                    self.mark_scalar(e, cb, cb_sum, rows, locals);
                }
            }
        }
    }

    fn emit_wrong_update_target(&mut self) {
        self.errors.push(Diagnostic::error(
            self.current_span,
            "`update` callback must update the target/existing row (first parameter)",
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn check_and_mark_updater(
        &mut self,
        scalar: &'a ScalarIr,
        cb: &'a QueryCallbackIr,
        cb_sum: &CallbackSummary<'a>,
        table: &str,
        expected_base: Option<ExpectedBase>,
        rows: &HashMap<RowId, RowBinding<'_>>,
        locals: &HashMap<LocalId, AbsVal<'a>>,
    ) {
        match &scalar.kind {
            ScalarIrKind::Row(rid) => {
                if let Some(exp) = expected_base
                    && exp != ExpectedBase::Row(*rid)
                {
                    self.emit_wrong_update_target();
                }
            }
            ScalarIrKind::TupleIndex { expr, index } => {
                if let Some(exp) = expected_base
                    && let ScalarIrKind::Row(rid) = expr.kind
                    && exp != ExpectedBase::TupleElem(rid, *index)
                {
                    self.emit_wrong_update_target();
                }
            }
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
                    self.mark_scalar(expr, cb, cb_sum, rows, locals);
                }
                self.check_and_mark_updater(base, cb, cb_sum, table, expected_base, rows, locals);
            }
            ScalarIrKind::CallbackCall { capture, args } => {
                if let Some(callee) = cb_sum.lookup_capture(cb, *capture, locals) {
                    let fallback = RelInfo::implicit_empty();
                    if args.len() == 2
                        && let (Some(l_ref), Some(r_ref)) =
                            (scalar_expected_base(&args[0]), scalar_expected_base(&args[1]))
                    {
                        let lr = match resolve_scalar_binding(&args[0], rows) {
                            Some(RowBinding::Single(r)) => r,
                            _ => &fallback,
                        };
                        let rr = match resolve_scalar_binding(&args[1], rows) {
                            Some(RowBinding::Single(r)) => r,
                            _ => &fallback,
                        };
                        if let Some(lit) = callee.literal {
                            let inner_rows = pair_row_map(&lit.param, lr, rr);
                            let inner_exp = match (&lit.param, expected_base) {
                                (QueryParamIr::Tuple(rs), Some(exp)) if rs.len() == 2 => {
                                    if exp == l_ref {
                                        Some(ExpectedBase::Row(rs[0]))
                                    } else if exp == r_ref {
                                        Some(ExpectedBase::Row(rs[1]))
                                    } else {
                                        None
                                    }
                                }
                                (QueryParamIr::Row(ir), Some(exp)) => {
                                    if exp == l_ref {
                                        Some(ExpectedBase::TupleElem(*ir, 0))
                                    } else if exp == r_ref {
                                        Some(ExpectedBase::TupleElem(*ir, 1))
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            };
                            if expected_base.is_some() && inner_exp.is_none() {
                                self.emit_wrong_update_target();
                            }
                            self.check_and_mark_updater(
                                &lit.body, lit, callee, table, inner_exp, &inner_rows, locals,
                            );
                        } else {
                            if expected_base.is_some_and(|exp| exp != l_ref && exp != r_ref) {
                                self.emit_wrong_update_target();
                            }
                            for f in &callee.pair_fields.0 {
                                self.mark_field(lr, f);
                            }
                            for f in &callee.pair_fields.1 {
                                self.mark_field(rr, f);
                            }
                        }
                        return;
                    }
                    if args.len() == 1 {
                        if let ScalarIrKind::Row(rid) = args[0].kind
                            && let Some(RowBinding::Pair(lr, rr)) = rows.get(&rid).copied()
                        {
                            if let Some(lit) = callee.literal {
                                let inner_rows = pair_row_map(&lit.param, lr, rr);
                                let inner_exp = match (&lit.param, expected_base) {
                                    (QueryParamIr::Tuple(rs), Some(ExpectedBase::TupleElem(er, idx)))
                                        if er == rid && idx < rs.len() =>
                                    {
                                        Some(ExpectedBase::Row(rs[idx]))
                                    }
                                    (QueryParamIr::Row(ir), Some(ExpectedBase::TupleElem(er, idx)))
                                        if er == rid =>
                                    {
                                        Some(ExpectedBase::TupleElem(*ir, idx))
                                    }
                                    _ => None,
                                };
                                if expected_base.is_some() && inner_exp.is_none() {
                                    self.emit_wrong_update_target();
                                }
                                self.check_and_mark_updater(
                                    &lit.body, lit, callee, table, inner_exp, &inner_rows, locals,
                                );
                            } else {
                                if expected_base.is_some_and(|exp| {
                                    !matches!(exp, ExpectedBase::TupleElem(er, _) if er == rid)
                                }) {
                                    self.emit_wrong_update_target();
                                }
                                for f in &callee.pair_fields.0 {
                                    self.mark_field(lr, f);
                                }
                                for f in &callee.pair_fields.1 {
                                    self.mark_field(rr, f);
                                }
                            }
                            return;
                        }
                        if let Some(arg_ref) = scalar_expected_base(&args[0]) {
                            let rinfo = match resolve_scalar_binding(&args[0], rows) {
                                Some(RowBinding::Single(r)) => r,
                                _ => &fallback,
                            };
                            if let Some(lit) = callee.literal {
                                let inner_rows = single_row_map(&lit.param, rinfo);
                                let inner_exp = match (&lit.param, expected_base) {
                                    (QueryParamIr::Row(ir), Some(exp)) if exp == arg_ref => {
                                        Some(ExpectedBase::Row(*ir))
                                    }
                                    _ => None,
                                };
                                if expected_base.is_some() && inner_exp.is_none() {
                                    self.emit_wrong_update_target();
                                }
                                self.check_and_mark_updater(
                                    &lit.body, lit, callee, table, inner_exp, &inner_rows, locals,
                                );
                            } else {
                                if expected_base.is_some_and(|exp| exp != arg_ref) {
                                    self.emit_wrong_update_target();
                                }
                                for f in &callee.single_fields {
                                    self.mark_field(rinfo, f);
                                }
                            }
                            return;
                        }
                    }
                }
                if let Some(exp) = expected_base
                    && !args.iter().any(|a| scalar_may_carry_base(a, exp))
                {
                    self.emit_wrong_update_target();
                }
                for arg in args {
                    if !matches!(
                        arg.kind,
                        ScalarIrKind::Row(_) | ScalarIrKind::TupleIndex { .. }
                    ) {
                        self.mark_scalar(arg, cb, cb_sum, rows, locals);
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

#[derive(Clone, Copy)]
enum RowBinding<'a> {
    Single(&'a RelInfo),
    Pair(&'a RelInfo, &'a RelInfo),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectedBase {
    Row(RowId),
    TupleElem(RowId, usize),
}

fn scalar_expected_base(s: &ScalarIr) -> Option<ExpectedBase> {
    match &s.kind {
        ScalarIrKind::Row(rid) => Some(ExpectedBase::Row(*rid)),
        ScalarIrKind::TupleIndex { expr, index } => match expr.kind {
            ScalarIrKind::Row(rid) => Some(ExpectedBase::TupleElem(rid, *index)),
            _ => None,
        },
        _ => None,
    }
}

fn scalar_may_carry_base(s: &ScalarIr, exp: ExpectedBase) -> bool {
    match &s.kind {
        ScalarIrKind::Row(rid) => match exp {
            ExpectedBase::Row(e) | ExpectedBase::TupleElem(e, _) => *rid == e,
        },
        ScalarIrKind::TupleIndex { expr, index } => match &expr.kind {
            ScalarIrKind::Row(rid) => exp == ExpectedBase::TupleElem(*rid, *index),
            ScalarIrKind::Tuple(elems) => elems
                .get(*index)
                .is_some_and(|e| scalar_may_carry_base(e, exp)),
            _ => scalar_may_carry_base(expr, exp),
        },
        ScalarIrKind::RecordUpdate { base, .. } => scalar_may_carry_base(base, exp),
        ScalarIrKind::Tuple(elems) => elems.iter().any(|e| scalar_may_carry_base(e, exp)),
        ScalarIrKind::If {
            then_expr,
            else_expr,
            ..
        } => scalar_may_carry_base(then_expr, exp) || scalar_may_carry_base(else_expr, exp),
        ScalarIrKind::CallbackCall { args, .. } => {
            args.iter().any(|a| scalar_may_carry_base(a, exp))
        }
        _ => false,
    }
}

fn resolve_scalar_binding<'a>(
    s: &ScalarIr,
    rows: &HashMap<RowId, RowBinding<'a>>,
) -> Option<RowBinding<'a>> {
    match &s.kind {
        ScalarIrKind::Row(rid) => rows.get(rid).copied(),
        ScalarIrKind::Tuple(elems) if elems.len() == 2 => match (
            resolve_scalar_binding(&elems[0], rows),
            resolve_scalar_binding(&elems[1], rows),
        ) {
            (Some(RowBinding::Single(l)), Some(RowBinding::Single(r))) => {
                Some(RowBinding::Pair(l, r))
            }
            _ => None,
        },
        ScalarIrKind::TupleIndex { expr, index } => match resolve_scalar_binding(expr, rows) {
            Some(RowBinding::Pair(l, _)) if *index == 0 => Some(RowBinding::Single(l)),
            Some(RowBinding::Pair(_, r)) if *index == 1 => Some(RowBinding::Single(r)),
            _ => None,
        },
        _ => None,
    }
}

fn scalar_field_origins(
    expr: &ScalarIr,
    rows: &HashMap<RowId, RowBinding<'_>>,
) -> BTreeSet<(String, String)> {
    match &expr.kind {
        ScalarIrKind::Col { row, field } => match rows.get(row) {
            Some(RowBinding::Single(r)) => r.cols.get(field).cloned().unwrap_or_default(),
            _ => BTreeSet::new(),
        },
        ScalarIrKind::Field { expr: base, field } => match resolve_scalar_binding(base, rows) {
            Some(RowBinding::Single(r)) => r.cols.get(field).cloned().unwrap_or_default(),
            _ => BTreeSet::new(),
        },
        _ => BTreeSet::new(),
    }
}

fn is_inline_empty_updater(scalar: &ScalarIr) -> bool {
    match &scalar.kind {
        ScalarIrKind::Row(_) => true,
        ScalarIrKind::TupleIndex { expr, .. } => matches!(expr.kind, ScalarIrKind::Row(_)),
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

fn single_row_map<'a>(
    param: &QueryParamIr,
    base: &'a RelInfo,
) -> HashMap<RowId, RowBinding<'a>> {
    let mut map = HashMap::new();
    if let QueryParamIr::Row(rid) = param {
        map.insert(*rid, RowBinding::Single(base));
    }
    map
}

fn pair_row_map<'a>(
    param: &QueryParamIr,
    left: &'a RelInfo,
    right: &'a RelInfo,
) -> HashMap<RowId, RowBinding<'a>> {
    let mut map = HashMap::new();
    match param {
        QueryParamIr::Tuple(rids) if rids.len() == 2 => {
            map.insert(rids[0], RowBinding::Single(left));
            map.insert(rids[1], RowBinding::Single(right));
        }
        QueryParamIr::Row(rid) => {
            map.insert(*rid, RowBinding::Pair(left, right));
        }
        _ => {}
    }
    map
}

fn is_explicit_proj_scalar(
    s: &ScalarIr,
    cb: &QueryCallbackIr,
    locals: &HashMap<LocalId, AbsVal<'_>>,
) -> bool {
    match &s.kind {
        ScalarIrKind::RecordLit(_) => true,
        ScalarIrKind::RecordUpdate { base, .. } => is_explicit_proj_scalar(base, cb, locals),
        ScalarIrKind::If {
            then_expr,
            else_expr,
            ..
        } => is_explicit_proj_scalar(then_expr, cb, locals)
            && is_explicit_proj_scalar(else_expr, cb, locals),
        ScalarIrKind::CallbackCall { capture, .. } => cb
            .captures
            .iter()
            .find(|c| c.index == *capture)
            .and_then(|cap| match locals.get(&cap.local) {
                Some(AbsVal::Callback(callee)) => Some(callee.explicit_proj),
                _ => None,
            })
            .unwrap_or(false),
        _ => false,
    }
}

fn summarize_callback<'a>(
    cb: &'a QueryCallbackIr,
    locals: &HashMap<LocalId, AbsVal<'a>>,
) -> CallbackSummary<'a> {
    let mut captured_cbs = BTreeMap::new();
    for cap in &cb.captures {
        if let Some(AbsVal::Callback(callee)) = locals.get(&cap.local) {
            captured_cbs.insert(cap.index, callee.clone());
        }
    }
    let mut summary = CallbackSummary {
        literal: Some(cb),
        captured_cbs,
        single_fields: BTreeSet::new(),
        pair_fields: (BTreeSet::new(), BTreeSet::new()),
        reads_all: false,
        explicit_proj: is_explicit_proj_scalar(&cb.body, cb, locals),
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
        ScalarIrKind::Field { expr, field } => {
            if let ScalarIrKind::TupleIndex { expr: inner, index } = &expr.kind
                && let ScalarIrKind::Row(row) = &inner.kind
                && let QueryParamIr::Row(r) = &cb.param
                && r == row
            {
                if *index == 0 {
                    out.pair_fields.0.insert(field.clone());
                } else if *index == 1 {
                    out.pair_fields.1.insert(field.clone());
                }
                return;
            }
            collect_cb_fields(expr, cb, locals, out);
        }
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
                if args.len() == 1 {
                    if let ScalarIrKind::Row(rid) = args[0].kind {
                        match &cb.param {
                            QueryParamIr::Row(r) if *r == rid => {
                                out.single_fields.extend(callee.single_fields.iter().cloned());
                                out.pair_fields.0.extend(callee.pair_fields.0.iter().cloned());
                                out.pair_fields.1.extend(callee.pair_fields.1.iter().cloned());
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
                    if let ScalarIrKind::TupleIndex { expr, index } = &args[0].kind
                        && let ScalarIrKind::Row(rid) = expr.kind
                        && let QueryParamIr::Row(r) = &cb.param
                        && *r == rid
                    {
                        if *index == 0 {
                            out.pair_fields.0.extend(callee.single_fields.iter().cloned());
                        } else if *index == 1 {
                            out.pair_fields.1.extend(callee.single_fields.iter().cloned());
                        }
                        return;
                    }
                }
                if args.len() == 2
                    && let (Some(l_ref), Some(r_ref)) =
                        (scalar_expected_base(&args[0]), scalar_expected_base(&args[1]))
                {
                    let (p0, p1) = match &cb.param {
                        QueryParamIr::Tuple(rs) if rs.len() == 2 => {
                            (Some(ExpectedBase::Row(rs[0])), Some(ExpectedBase::Row(rs[1])))
                        }
                        QueryParamIr::Row(r) => (
                            Some(ExpectedBase::TupleElem(*r, 0)),
                            Some(ExpectedBase::TupleElem(*r, 1)),
                        ),
                        _ => (None, None),
                    };
                    if Some(l_ref) == p0 && Some(r_ref) == p1 {
                        out.pair_fields
                            .0
                            .extend(callee.pair_fields.0.iter().cloned());
                        out.pair_fields
                            .1
                            .extend(callee.pair_fields.1.iter().cloned());
                        return;
                    }
                    if Some(r_ref) == p0 && Some(l_ref) == p1 {
                        out.pair_fields
                            .0
                            .extend(callee.pair_fields.1.iter().cloned());
                        out.pair_fields
                            .1
                            .extend(callee.pair_fields.0.iter().cloned());
                        return;
                    }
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
        | ScalarIrKind::InParam { expr, .. }
        | ScalarIrKind::TupleIndex { expr, .. } => collect_cb_fields(expr, cb, locals, out),
        ScalarIrKind::Tuple(elems) => {
            for e in elems {
                collect_cb_fields(e, cb, locals, out);
            }
        }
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

fn eval_lvalue_read<'a>(lv: &LValueIr, locals: &HashMap<LocalId, AbsVal<'a>>) -> AbsVal<'a> {
    match lv {
        LValueIr::Local(id) => locals.get(id).cloned().unwrap_or(AbsVal::Other),
        LValueIr::Field { base, field } => {
            if let AbsVal::Struct(mut map) = eval_lvalue_read(base, locals) {
                map.remove(field).unwrap_or(AbsVal::Other)
            } else {
                AbsVal::Other
            }
        }
        LValueIr::Deref(_) => AbsVal::Other,
    }
}

fn strip_ptrs<'a>(v: AbsVal<'a>) -> AbsVal<'a> {
    match v {
        AbsVal::Ptr(_) => AbsVal::Other,
        AbsVal::List(e) => AbsVal::List(Box::new(strip_ptrs(*e))),
        AbsVal::Tuple(ts) => AbsVal::Tuple(ts.into_iter().map(strip_ptrs).collect()),
        AbsVal::Struct(fs) => {
            AbsVal::Struct(fs.into_iter().map(|(k, val)| (k, strip_ptrs(val))).collect())
        }
        AbsVal::Enum(vs) => AbsVal::Enum(
            vs.into_iter()
                .map(|(k, p)| {
                    (
                        k,
                        EnumPayloadAbs {
                            tuple: p.tuple.into_iter().map(strip_ptrs).collect(),
                            fields: p
                                .fields
                                .into_iter()
                                .map(|(fk, fv)| (fk, strip_ptrs(fv)))
                                .collect(),
                        },
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

fn taint_escaped_val<'a>(v: AbsVal<'a>) -> AbsVal<'a> {
    match v {
        AbsVal::Rel(mut r) => {
            r.shape = RelShape::Implicit;
            if let RelOrigin::Base {
                ref mut filtered, ..
            } = r.origin
            {
                *filtered = false;
            }
            AbsVal::Rel(r)
        }
        AbsVal::Mod {
            is_insert,
            has_on_conflict,
            has_returning,
            ..
        } => AbsVal::Mod {
            table: None,
            is_insert,
            has_on_conflict,
            has_returning,
        },
        AbsVal::Callback(mut c) => {
            c.literal = None;
            c.captured_cbs.clear();
            c.reads_all = true;
            c.explicit_proj = false;
            AbsVal::Callback(c)
        }
        other => other,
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

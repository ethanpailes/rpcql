//! Cross-crate tests: rpcql source compiled by `rpcql-compiler`, evaluated by `rpcql-interp`.
//!
//! Besides checking values, most relational tests run an `audit` over the evaluated plan. It checks
//! invariants that SQL backends rely on: concrete row types, no leftover staging nodes, in-scope
//! `RowId`s, and a `referenced_schema` that covers every column the plan reads.

use rpcql_compiler::loader::MemoryModuleLoader;
use rpcql_compiler::{compile_for_tests, compile_with_loader};
use rpcql_core::{
    BinOp, Catalog, CompiledModule, CompiledTestPlan, Literal, MockDialect, ModPlan, ModPlanKind,
    OnConflictAction, ParamValue, RelGraph, RelId, RelNodeKind, RowCardinality, RowId, ScalarIr,
    ScalarIrKind, TableSchema, Type, compute_needed_cols,
};
use rpcql_interp::{
    EnumPayload, EnumTemplatePayload, Interpreter, MockRuntime, MockScalar,
    ResultTemplate, RuntimeError, TestDbHost, Value, format_value,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

type V = Value<MockScalar>;

fn catalog() -> Catalog {
    let string = || Type::scalar("string");
    let table = |name: &str, cols: Vec<(&str, Type)>| {
        TableSchema::new(
            name,
            cols.into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<BTreeMap<_, _>>(),
        )
    };
    let mut cat = Catalog::new();
    cat.add_table(table(
        "users",
        vec![
            ("id", Type::int()),
            ("name", string()),
            ("active", Type::bool()),
            ("age", Type::maybe(Type::int())),
            ("score", Type::int()),
        ],
    ));
    cat.add_table(table(
        "orders",
        vec![
            ("order_id", Type::int()),
            ("user_id", Type::int()),
            ("amount", Type::int()),
            ("note", Type::maybe(string())),
        ],
    ));
    cat.add_table(table(
        "archive",
        vec![("id", Type::int()), ("name", string())],
    ));
    cat
}

fn compile_multi(entry: &str, modules: &[(&str, &str)]) -> Result<CompiledModule, String> {
    let mut loader = MemoryModuleLoader::new();
    for (path, src) in modules {
        loader.insert(
            path.split("::").map(str::to_string).collect(),
            src.to_string(),
        );
    }
    compile_with_loader(entry, &loader, &catalog(), &MockDialect)
        .map(|o| o.module)
        .map_err(|ds| format_diags(entry, &ds))
}

// ---- Plan rendering and auditing ----

fn show(s: &ScalarIr) -> String {
    let list = |xs: &[ScalarIr]| xs.iter().map(show).collect::<Vec<_>>().join(", ");
    let fields = |fs: &[(String, ScalarIr)]| {
        fs.iter()
            .map(|(k, v)| format!("{k}: {}", show(v)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match &s.kind {
        ScalarIrKind::Literal(l) => match l {
            Literal::Int(n) => n.to_string(),
            Literal::Bool(b) => b.to_string(),
            Literal::String(t) => format!("{t:?}"),
            Literal::Unknown => "unknown".to_string(),
            other => format!("{other:?}"),
        },
        ScalarIrKind::Col { row, field } => format!("r{}.{field}", row.0),
        ScalarIrKind::Row(r) => format!("r{}", r.0),
        ScalarIrKind::Param(i) => format!("${i}"),
        ScalarIrKind::Unary { op, expr } => format!("{op}({})", show(expr)),
        ScalarIrKind::Binary { op, left, right } => {
            format!("({} {op} {})", show(left), show(right))
        }
        ScalarIrKind::InList { expr, items } => format!("{} in [{}]", show(expr), list(items)),
        ScalarIrKind::InParam { expr, param } => format!("{} in ${param}", show(expr)),
        ScalarIrKind::IsUnknown(e) => format!("is_unknown({})", show(e)),
        ScalarIrKind::Cast { expr, target } => format!("cast({}, {target})", show(expr)),
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => format!(
            "if {} {{{}}} else {{{}}}",
            show(cond),
            show(then_expr),
            show(else_expr)
        ),
        ScalarIrKind::HostCall { name, args } => format!("{name}({})", list(args)),
        ScalarIrKind::Agg { kind, arg } => format!(
            "{kind:?}({})",
            arg.as_ref().map(|a| show(a)).unwrap_or_default()
        ),
        ScalarIrKind::WindowCall { kind, args } => format!("{kind:?}({})", list(args)),
        ScalarIrKind::RecordLit(fs) => format!("{{{}}}", fields(fs)),
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => format!(
            "{}{{{}; -{removes:?}; {renames:?}}}",
            show(base),
            fields(assigns)
        ),
        other => format!("STAGED({other:?})"),
    }
}

fn show_rel(g: &RelGraph, id: RelId) -> String {
    let r = |x: &RelId| show_rel(g, *x);
    match &g.nodes[id.0 as usize].kind {
        RelNodeKind::Scan { table } => table.clone(),
        RelNodeKind::Filter { input, row, pred } => {
            format!("{}.filter(r{} -> {})", r(input), row.0, show(pred))
        }
        RelNodeKind::Map { input, row, proj } => {
            format!("{}.map(r{} -> {})", r(input), row.0, show(proj))
        }
        RelNodeKind::Join {
            kind,
            left,
            right,
            left_row,
            right_row,
            pred,
            proj,
            merged_keys,
        } => format!(
            "{}.{kind:?}Join({}, (r{}, r{}) -> {}, {}, keys={:?})",
            r(left),
            r(right),
            left_row.0,
            right_row.0,
            pred.as_ref().map(show).unwrap_or_default(),
            proj.as_ref().map(show).unwrap_or_default(),
            merged_keys.iter().map(|(k, _)| k).collect::<Vec<_>>()
        ),
        RelNodeKind::GroupBy {
            input,
            row,
            keys,
            proj,
        } => format!(
            "{}.group_by({keys:?}, r{} -> {})",
            r(input),
            row.0,
            show(proj)
        ),
        RelNodeKind::Aggregate { input, row, proj } => {
            format!("{}.aggregate(r{} -> {})", r(input), row.0, show(proj))
        }
        RelNodeKind::Window {
            input,
            row,
            partition_by,
            proj,
            ..
        } => format!(
            "{}.window({partition_by:?}, r{} -> {})",
            r(input),
            row.0,
            show(proj)
        ),
        RelNodeKind::Sort { input, keys } => format!(
            "{}.sort({:?})",
            r(input),
            keys.iter().map(|k| &k.field).collect::<Vec<_>>()
        ),
        RelNodeKind::Limit { input, count } => format!("{}.limit({count})", r(input)),
        RelNodeKind::Offset { input, count } => format!("{}.offset({count})", r(input)),
        RelNodeKind::Distinct { input } => format!("{}.distinct()", r(input)),
        RelNodeKind::SetOp { kind, left, right } => format!("({} {kind:?} {})", r(left), r(right)),
    }
}

fn show_graph(g: &RelGraph) -> String {
    show_rel(g, g.root)
}

fn show_plan(p: &ModPlan) -> String {
    let set = |assigns: &[(String, ScalarIr)]| {
        assigns
            .iter()
            .map(|(k, v)| format!("{k}={}", show(v)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let row = |values: &[ScalarIr]| {
        format!(
            "[{}]",
            values.iter().map(show).collect::<Vec<_>>().join(", ")
        )
    };
    let conflict = |oc: &Option<rpcql_core::OnConflictClause>| match oc {
        None => String::new(),
        Some(c) => {
            let action = match &c.action {
                OnConflictAction::DoNothing => "do nothing".to_string(),
                OnConflictAction::DoUpdate {
                    existing_row,
                    excluded_row,
                    assignments,
                } => format!(
                    "(r{}, r{}) set {}",
                    existing_row.0,
                    excluded_row.0,
                    set(assignments)
                ),
            };
            format!(" on conflict ({}) {action}", c.target.join(", "))
        }
    };
    let filters = |preds: &[(RowId, ScalarIr)], exists: &[rpcql_core::ModExistsFilter]| {
        let preds = preds.iter().map(|(r, e)| format!("r{}: {}", r.0, show(e)));
        let exists = exists.iter().map(|f| {
            format!(
                "{}exists({}, (r{}, r{}) -> {})",
                if f.positive { "" } else { "not " },
                show_graph(&f.source),
                f.left_row.0,
                f.right_row.0,
                show(&f.pred)
            )
        });
        let all: Vec<_> = preds.chain(exists).collect();
        if all.is_empty() {
            String::new()
        } else {
            format!(" where {}", all.join(" and "))
        }
    };
    let body = match &p.kind {
        ModPlanKind::InsertValues {
            columns,
            values,
            on_conflict,
        } => format!(
            "insert ({}) {}{}",
            columns.join(", "),
            row(values),
            conflict(on_conflict)
        ),
        ModPlanKind::InsertMany {
            columns,
            rows,
            on_conflict,
        } => format!(
            "insert many ({}) [{}]{}",
            columns.join(", "),
            rows.iter().map(|r| row(r)).collect::<Vec<_>>().join(", "),
            conflict(on_conflict)
        ),
        ModPlanKind::InsertRel {
            columns,
            source,
            on_conflict,
        } => format!(
            "insert ({}) {}{}",
            columns.join(", "),
            show_graph(source),
            conflict(on_conflict)
        ),
        ModPlanKind::Update {
            predicates,
            exists_filters,
            from,
            assignments,
            row,
        } => {
            let from = from.as_ref().map(|f| {
                format!(
                    " from {} as r{} on {}",
                    show_graph(&f.source),
                    f.source_row.0,
                    show(&f.pred)
                )
            });
            format!(
                "update r{} set {}{}{}",
                row.0,
                set(assignments),
                from.unwrap_or_default(),
                filters(predicates, exists_filters)
            )
        }
        ModPlanKind::Delete {
            predicates,
            exists_filters,
        } => format!("delete{}", filters(predicates, exists_filters)),
    };
    let returning = p
        .returning
        .as_ref()
        .map(|r| format!(" returning r{} -> {}", r.row.0, show(&r.proj)));
    body + &returning.unwrap_or_default()
}

/// Collects invariant violations.
struct Audit<'a> {
    module: &'a CompiledModule,
    problems: BTreeSet<String>,
}

impl Audit<'_> {
    fn scalar(&mut self, s: &ScalarIr, rows: &[RowId], ctx: &str) {
        if s.ty.has_type_params() {
            self.problems.insert(format!(
                "{ctx}: `{}` has unresolved generic type `{}`",
                show(s),
                s.ty
            ));
        }
        let mut row_ok = |r: &RowId| {
            if !rows.contains(r) {
                self.problems.insert(format!(
                    "{ctx}: `{}` refers to a row that is not in scope",
                    show(s)
                ));
            }
        };
        match &s.kind {
            ScalarIrKind::Row(r) => {
                row_ok(r);
                if !matches!(s.ty, Type::Record(_)) {
                    self.problems.insert(format!(
                        "{ctx}: row `{}` has non-record type `{}`",
                        show(s),
                        s.ty
                    ));
                }
            }
            ScalarIrKind::Col { row, .. } => {
                row_ok(row);
                if !s.ty.is_column_type() && !s.ty.has_type_params() {
                    self.problems.insert(format!(
                        "{ctx}: column `{}` has non-column type `{}`",
                        show(s),
                        s.ty
                    ));
                }
            }
            ScalarIrKind::Capture(_)
            | ScalarIrKind::InCapture { .. }
            | ScalarIrKind::CallbackCall { .. } => {
                self.problems
                    .insert(format!("{ctx}: staging node left in plan"));
            }
            ScalarIrKind::Literal(_) | ScalarIrKind::Param(_) => {}
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. }
            | ScalarIrKind::InParam { expr, .. } => self.scalar(expr, rows, ctx),
            ScalarIrKind::Binary { left, right, .. } => {
                self.scalar(left, rows, ctx);
                self.scalar(right, rows, ctx);
            }
            ScalarIrKind::InList { expr, items } => {
                self.scalar(expr, rows, ctx);
                items.iter().for_each(|i| self.scalar(i, rows, ctx));
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                for e in [cond, then_expr, else_expr] {
                    self.scalar(e, rows, ctx);
                }
            }
            ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
                args.iter().for_each(|a| self.scalar(a, rows, ctx));
            }
            ScalarIrKind::Agg { arg, .. } => {
                if let Some(a) = arg {
                    self.scalar(a, rows, ctx);
                }
            }
            ScalarIrKind::RecordLit(fs) => fs.iter().for_each(|(_, e)| self.scalar(e, rows, ctx)),
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                self.scalar(base, rows, ctx);
                assigns.iter().for_each(|(_, e)| self.scalar(e, rows, ctx));
            }
        }
    }

    fn column(&mut self, table: &str, col: &str) {
        match self.module.referenced_schema.tables.get(table) {
            None => {
                self.problems
                    .insert(format!("table `{table}` is missing from referenced_schema"));
            }
            Some(t) if !t.columns.contains_key(col) => {
                self.problems.insert(format!(
                    "column `{table}.{col}` is missing from referenced_schema"
                ));
            }
            _ => {}
        }
    }

    fn graph(&mut self, g: &RelGraph) {
        let mut seen = BTreeSet::new();
        let mut todo = vec![g.root];
        while let Some(id) = todo.pop() {
            if !seen.insert(id.0) {
                continue;
            }
            let n = &g.nodes[id.0 as usize];
            if !matches!(n.row_type, Type::Record(_)) || n.row_type.has_type_params() {
                self.problems.insert(format!(
                    "`{}` has row type `{}`",
                    show_rel(g, id),
                    n.row_type
                ));
            }
            if let RelNodeKind::Map { proj, .. }
            | RelNodeKind::GroupBy { proj, .. }
            | RelNodeKind::Aggregate { proj, .. }
            | RelNodeKind::Window { proj, .. }
            | RelNodeKind::Join {
                proj: Some(proj), ..
            } = &n.kind
                && let (Ok(fields), Type::Record(rec)) =
                    (rpcql_core::expand_record(proj), &n.row_type)
                && !fields.keys().eq(rec.fields.keys())
            {
                self.problems.insert(format!(
                    "`{}` projects columns {:?} but has row type `{}`",
                    show_rel(g, id),
                    fields.keys(),
                    n.row_type
                ));
            }
            match &n.kind {
                RelNodeKind::Scan { .. } => {}
                RelNodeKind::Filter {
                    input,
                    row,
                    pred: e,
                }
                | RelNodeKind::Map {
                    input,
                    row,
                    proj: e,
                }
                | RelNodeKind::GroupBy {
                    input,
                    row,
                    proj: e,
                    ..
                }
                | RelNodeKind::Aggregate {
                    input,
                    row,
                    proj: e,
                }
                | RelNodeKind::Window {
                    input,
                    row,
                    proj: e,
                    ..
                } => {
                    self.scalar(e, &[*row], "rel op");
                    todo.push(*input);
                }
                RelNodeKind::Join {
                    left,
                    right,
                    left_row,
                    right_row,
                    pred,
                    proj,
                    ..
                } => {
                    for e in [pred, proj].into_iter().flatten() {
                        self.scalar(e, &[*left_row, *right_row], "join");
                    }
                    todo.extend([*left, *right]);
                }
                RelNodeKind::Sort { input, .. }
                | RelNodeKind::Limit { input, .. }
                | RelNodeKind::Offset { input, .. }
                | RelNodeKind::Distinct { input } => todo.push(*input),
                RelNodeKind::SetOp { left, right, .. } => todo.extend([*left, *right]),
            }
        }
        match compute_needed_cols(g) {
            Err(e) => {
                self.problems
                    .insert(format!("column pruning failed: {}", e.0));
            }
            Ok(needed) => {
                for id in seen {
                    if let RelNodeKind::Scan { table } = &g.nodes[id as usize].kind {
                        if !self.module.referenced_schema.tables.contains_key(table) {
                            self.problems.insert(format!(
                                "table `{table}` is missing from referenced_schema"
                            ));
                        }
                        for c in needed.get(&RelId(id)).into_iter().flatten() {
                            self.column(table, c);
                        }
                    }
                }
            }
        }
    }

    /// Audits a joined source, counting only the columns the statement itself uses as read.
    fn source(&mut self, g: &RelGraph, used: &BTreeSet<String>) {
        let mut g = g.clone();
        if let Type::Record(rec) = &mut g.nodes[g.root.0 as usize].row_type {
            rec.fields.retain(|c, _| used.contains(c));
        }
        self.graph(&g);
    }

    fn target_cols(&mut self, s: &ScalarIr, row: RowId, table: &str) {
        let mut cols = BTreeSet::new();
        collect_cols(s, row, &mut cols);
        for c in cols {
            self.column(table, &c);
        }
    }

    fn plan(&mut self, p: &ModPlan) {
        let table = p.table.as_str();
        let on_conflict = match &p.kind {
            ModPlanKind::InsertValues {
                columns,
                values,
                on_conflict,
            } => {
                values.iter().for_each(|v| self.scalar(v, &[], "insert"));
                columns.iter().for_each(|c| self.column(table, c));
                on_conflict
            }
            ModPlanKind::InsertMany {
                columns,
                rows,
                on_conflict,
            } => {
                columns.iter().for_each(|c| self.column(table, c));
                for (c, v) in rows.iter().flat_map(|r| columns.iter().zip(r)) {
                    self.scalar(v, &[], "bulk insert");
                    if Some(&v.ty) != p.row_type.fields.get(c) {
                        self.problems
                            .insert(format!("bulk insert column `{c}` is bound as `{}`", v.ty));
                    }
                }
                on_conflict
            }
            ModPlanKind::InsertRel {
                columns,
                source,
                on_conflict,
            } => {
                if columns.is_empty() {
                    self.problems
                        .insert("insert from relation has no columns".to_string());
                }
                columns.iter().for_each(|c| self.column(table, c));
                self.graph(source);
                on_conflict
            }
            ModPlanKind::Update {
                predicates,
                exists_filters,
                from,
                assignments,
                row,
            } => {
                let mut rows = vec![*row];
                if let Some(f) = from {
                    rows.push(f.source_row);
                    self.scalar(&f.pred, &rows, "update_from_join");
                    self.target_cols(&f.pred, *row, table);
                    let mut used = BTreeSet::new();
                    collect_cols(&f.pred, f.source_row, &mut used);
                    for (_, e) in assignments {
                        collect_cols(e, f.source_row, &mut used);
                    }
                    self.source(&f.source, &used);
                }
                for (c, e) in assignments {
                    self.column(table, c);
                    self.scalar(e, &rows, "update");
                    self.target_cols(e, *row, table);
                }
                self.target_filters(table, predicates, exists_filters);
                &None
            }
            ModPlanKind::Delete {
                predicates,
                exists_filters,
            } => {
                self.target_filters(table, predicates, exists_filters);
                &None
            }
        };
        if let Some(oc) = on_conflict {
            oc.target.iter().for_each(|c| self.column(table, c));
            if let OnConflictAction::DoUpdate {
                existing_row,
                excluded_row,
                assignments,
            } = &oc.action
            {
                for (c, e) in assignments {
                    self.column(table, c);
                    self.scalar(e, &[*existing_row, *excluded_row], "on_conflict");
                    self.target_cols(e, *existing_row, table);
                    self.target_cols(e, *excluded_row, table);
                }
            }
        }
        if let Some(r) = &p.returning {
            self.scalar(&r.proj, &[r.row], "returning");
            self.target_cols(&r.proj, r.row, table);
        }
    }

    fn target_filters(
        &mut self,
        table: &str,
        predicates: &[(RowId, ScalarIr)],
        exists: &[rpcql_core::ModExistsFilter],
    ) {
        for (r, p) in predicates {
            self.scalar(p, &[*r], "target filter");
            self.target_cols(p, *r, table);
        }
        for f in exists {
            self.scalar(&f.pred, &[f.left_row, f.right_row], "exists filter");
            self.target_cols(&f.pred, f.left_row, table);
            let mut used = BTreeSet::new();
            collect_cols(&f.pred, f.right_row, &mut used);
            self.source(&f.source, &used);
        }
    }
}

fn collect_cols(s: &ScalarIr, target: RowId, out: &mut BTreeSet<String>) {
    let mut go = |e: &ScalarIr| collect_cols(e, target, out);
    match &s.kind {
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => go(expr),
        ScalarIrKind::Binary { left, right, .. } => {
            go(left);
            go(right);
        }
        ScalarIrKind::InList { expr, items } => {
            go(expr);
            items.iter().for_each(go);
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => [cond, then_expr, else_expr].into_iter().for_each(|e| go(e)),
        ScalarIrKind::HostCall { args, .. } => args.iter().for_each(go),
        ScalarIrKind::RecordLit(fs) => fs.iter().for_each(|(_, e)| go(e)),
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            go(base);
            assigns.iter().for_each(|(_, e)| go(e));
        }
        ScalarIrKind::Col { row, field } if *row == target => {
            out.insert(field.clone());
        }
        _ => {}
    }
}

fn audit_graphs<'a>(m: &CompiledModule, gs: impl IntoIterator<Item = &'a RelGraph>) -> Vec<String> {
    let mut a = Audit {
        module: m,
        problems: BTreeSet::new(),
    };
    gs.into_iter().for_each(|g| a.graph(g));
    a.problems.into_iter().collect()
}

fn audit_plan(m: &CompiledModule, p: &ModPlan) -> Vec<String> {
    let mut a = Audit {
        module: m,
        problems: BTreeSet::new(),
    };
    a.plan(p);
    a.problems.into_iter().collect()
}

// ---- In-memory database for `suite` tests ----

type Row = BTreeMap<String, V>;

/// Executes the subset of plans used by the `suite` tests below, materializing `EvalValueOutput`
/// the same way real runtimes do.
#[derive(Default, Clone)]
struct FakeDb {
    tables: BTreeMap<String, Vec<Row>>,
}

impl FakeDb {
    fn scalar(s: &ScalarIr, rows: &HashMap<RowId, &Row>, params: &[ParamValue<MockScalar>]) -> V {
        let ev = |e: &ScalarIr| Self::scalar(e, rows, params);
        match &s.kind {
            ScalarIrKind::Literal(l) => match l {
                Literal::Unknown => Value::Unknown,
                Literal::Int(n) => int(*n),
                Literal::Bool(b) => bool_v(*b),
                Literal::String(t) => str_v(t),
                other => panic!("unsupported literal {other:?}"),
            },
            ScalarIrKind::Param(i) => match &params[*i] {
                ParamValue::Scalar(v) => Value::Scalar(v.clone()),
                ParamValue::Unknown => Value::Unknown,
                ParamValue::List(_) => panic!("list parameter used as scalar"),
            },
            ScalarIrKind::Col { row, field } => rows[row][field].clone(),
            ScalarIrKind::Binary { op, left, right } => match (ev(left), ev(right)) {
                (Value::Unknown, _) | (_, Value::Unknown) => Value::Unknown,
                (Value::Scalar(MockScalar::Int(a)), Value::Scalar(MockScalar::Int(b))) => {
                    match op {
                        BinOp::Add => int(a + b),
                        BinOp::Gt => bool_v(a > b),
                        BinOp::Eq => bool_v(a == b),
                        other => panic!("unsupported operator {other}"),
                    }
                }
                (a, b) if *op == BinOp::Eq => bool_v(a == b),
                _ => panic!("unsupported operands for {op}"),
            },
            other => panic!("unsupported expression {other:?}"),
        }
    }

    fn record(s: &ScalarIr, rows: &HashMap<RowId, &Row>, params: &[ParamValue<MockScalar>]) -> Row {
        rpcql_core::expand_record(s)
            .unwrap()
            .iter()
            .map(|(k, e)| (k.clone(), Self::scalar(e, rows, params)))
            .collect()
    }

    fn rows(&self, g: &RelGraph, id: RelId, params: &[ParamValue<MockScalar>]) -> Vec<Row> {
        match &g.nodes[id.0 as usize].kind {
            RelNodeKind::Scan { table } => self.tables.get(table).cloned().unwrap_or_default(),
            RelNodeKind::Filter { input, row, pred } => self
                .rows(g, *input, params)
                .into_iter()
                .filter(|r| Self::scalar(pred, &HashMap::from([(*row, r)]), params) == bool_v(true))
                .collect(),
            RelNodeKind::Map { input, row, proj } => self
                .rows(g, *input, params)
                .iter()
                .map(|r| Self::record(proj, &HashMap::from([(*row, r)]), params))
                .collect(),
            RelNodeKind::Limit { input, count } => {
                let mut rows = self.rows(g, *input, params);
                rows.truncate(*count as usize);
                rows
            }
            other => panic!("unsupported relation {other:?}"),
        }
    }

    fn slot(
        &self,
        s: &rpcql_interp::QuerySlot,
        params: &[ParamValue<MockScalar>],
    ) -> Result<V, String> {
        let mut rows = self.rows(&s.graph, s.graph.root, params);
        match s.cardinality {
            RowCardinality::Many => Ok(Value::List(rows.into_iter().map(Value::Record).collect())),
            RowCardinality::Optional => Ok(rows.pop().map_or(Value::Unknown, Value::Record)),
            RowCardinality::One if rows.len() == 1 => Ok(Value::Record(rows.remove(0))),
            RowCardinality::One => Err(format!("one() matched {} row(s)", rows.len())),
        }
    }

    fn splice(t: ResultTemplate<MockScalar>, slots: &[V]) -> V {
        let all = |ts: Vec<ResultTemplate<MockScalar>>| {
            ts.into_iter()
                .map(|t| Self::splice(t, slots))
                .collect::<Vec<_>>()
        };
        let named = |fs: Vec<(String, ResultTemplate<MockScalar>)>| {
            fs.into_iter()
                .map(|(k, t)| (k, Self::splice(t, slots)))
                .collect::<BTreeMap<_, _>>()
        };
        match t {
            ResultTemplate::Scalar(s) => Value::Scalar(s),
            ResultTemplate::Unknown => Value::Unknown,
            ResultTemplate::Unit => Value::Unit,
            ResultTemplate::Tuple(ts) => Value::Tuple(all(ts)),
            ResultTemplate::List(ts) => Value::List(all(ts)),
            ResultTemplate::Struct { struct_id, fields } => Value::Struct {
                struct_id,
                fields: named(fields),
            },
            ResultTemplate::Enum {
                enum_id,
                variant,
                payload,
            } => Value::Enum {
                enum_id,
                variant,
                payload: match payload {
                    EnumTemplatePayload::Unit => EnumPayload::Unit,
                    EnumTemplatePayload::Tuple(ts) => EnumPayload::Tuple(all(ts)),
                    EnumTemplatePayload::Struct(fs) => EnumPayload::Struct(named(fs)),
                },
            },
            ResultTemplate::Query(i) => slots[i].clone(),
        }
    }
}

impl TestDbHost<MockScalar> for FakeDb {
    fn exec_query(&mut self, m: &CompiledModule, name: &str, args: Vec<V>) -> Result<V, String> {
        let out = Interpreter::new(m, &MockRuntime)
            .eval_query_value(name, args)
            .map_err(|e| e.to_string())?;
        let slots = out
            .queries
            .iter()
            .map(|s| self.slot(s, &out.params))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::splice(out.template, &slots))
    }

    fn exec_modify(&mut self, m: &CompiledModule, name: &str, args: Vec<V>) -> Result<V, String> {
        let out = Interpreter::new(m, &MockRuntime)
            .eval_modify(name, args)
            .map_err(|e| e.to_string())?;
        let params = &out.params;
        let table = self.tables.entry(out.plan.table.clone()).or_default();
        let affected: Vec<Row> = match &out.plan.kind {
            ModPlanKind::InsertValues {
                columns, values, ..
            } => {
                let row: Row = columns
                    .iter()
                    .zip(values)
                    .map(|(c, v)| (c.clone(), Self::scalar(v, &HashMap::new(), params)))
                    .collect();
                table.push(row.clone());
                vec![row]
            }
            ModPlanKind::Delete { predicates, .. } => {
                let (gone, kept) = std::mem::take(table).into_iter().partition(|r| {
                    predicates.iter().all(|(id, p)| {
                        Self::scalar(p, &HashMap::from([(*id, r)]), params) == bool_v(true)
                    })
                });
                *table = kept;
                gone
            }
            other => return Err(format!("unsupported modification {other:?}")),
        };
        Ok(match &out.plan.returning {
            None => int(affected.len() as i64),
            Some(r) => Value::List(
                affected
                    .iter()
                    .map(|row| {
                        Value::Record(Self::record(
                            &r.proj,
                            &HashMap::from([(r.row, row)]),
                            params,
                        ))
                    })
                    .collect(),
            ),
        })
    }

    fn seed_rows(&mut self, table: &str, rows: Vec<Vec<(String, V)>>) -> Result<(), String> {
        let t = self.tables.entry(table.to_string()).or_default();
        t.extend(rows.into_iter().map(|r| r.into_iter().collect()));
        Ok(())
    }
}

fn compile_plan(entry: &str, modules: &[(&str, &str)]) -> Result<CompiledTestPlan, String> {
    let mut loader = MemoryModuleLoader::new();
    for (path, src) in modules {
        loader.insert(
            path.split("::").map(str::to_string).collect(),
            src.to_string(),
        );
    }
    compile_for_tests(entry, Vec::new(), &loader, &catalog(), &MockDialect)
        .map_err(|ds| format_diags(entry, &ds))
}

/// Runs every test case, returning `(name, outcome)` in declaration order.
fn run_suites(plan: &CompiledTestPlan) -> Vec<(String, Result<(), RuntimeError>)> {
    let interp = Interpreter::new(&plan.module, &MockRuntime);
    let eval_row = |cols: &[(String, rpcql_core::ExprIr)]| {
        cols.iter()
            .map(|(c, e)| {
                (
                    c.clone(),
                    interp.eval_expr_standalone(e).expect("seed value"),
                )
            })
            .collect::<Vec<_>>()
    };
    let load = |id: Option<usize>| {
        let mut chain = Vec::new();
        let mut cur = id;
        while let Some(i) = cur {
            let db = plan.dbs.iter().find(|d| d.id == i).unwrap();
            chain.push(db);
            cur = db.parent;
        }
        let mut out = FakeDb::default();
        for seed in chain.iter().rev().flat_map(|d| &d.seeds) {
            out.seed_rows(&seed.table, seed.rows.iter().map(|r| eval_row(r)).collect())
                .unwrap();
        }
        out
    };
    let mut results = Vec::new();
    for t in plan.suites.iter().flat_map(|s| &s.tests) {
        let base = load(t.db);
        if t.cases.is_empty() {
            let mut db = base.clone();
            results.push((t.name.clone(), interp.eval_test(t, vec![], &mut db)));
        }
        for c in &t.cases {
            let mut db = base.clone();
            let args: Result<Vec<_>, _> = c
                .args
                .iter()
                .map(|a| interp.eval_expr_standalone(a))
                .collect();
            let res = args.and_then(|args| interp.eval_test(t, args, &mut db));
            results.push((format!("{} [{}]", t.name, c.label), res));
        }
    }
    results
}

fn int(n: i64) -> V {
    Value::Scalar(MockScalar::Int(n))
}

fn bool_v(b: bool) -> V {
    Value::Scalar(MockScalar::Bool(b))
}

fn str_v(s: &str) -> V {
    Value::Scalar(MockScalar::Str(s.to_string()))
}

fn format_diags(src: &str, ds: &[rpcql_compiler::Diagnostic]) -> String {
    ds.iter()
        .map(|d| d.format(src))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- Test helpers ----

/// Compiles `src` with every catalog table imported.
fn module(src: &str) -> CompiledModule {
    let src = format!("import schema::*;\n{src}");
    compile_multi(&src, &[]).unwrap_or_else(|e| panic!("compile failed:\n{e}"))
}

fn eval_fn(m: &CompiledModule, name: &str) -> Result<V, RuntimeError> {
    Interpreter::new(m, &MockRuntime).eval_fn(name, Value::Unit)
}

/// Checks zero-argument helper `fn`s against their `format_value` rendering.
#[track_caller]
fn assert_fns(m: &CompiledModule, expected: &[(&str, &str)]) {
    for (name, want) in expected {
        let got = eval_fn(m, name).map(|v| format_value(&v));
        assert_eq!(got.as_deref(), Ok(*want), "`{name}`");
    }
}

/// Evaluates a zero-argument query, audits its graphs, and renders them.
#[track_caller]
fn query_text(m: &CompiledModule, name: &str) -> (Vec<String>, Vec<ParamValue<MockScalar>>) {
    let out = Interpreter::new(m, &MockRuntime)
        .eval_query_value(name, vec![])
        .unwrap_or_else(|e| panic!("`{name}` failed: {e}"));
    let problems = audit_graphs(m, out.queries.iter().map(|q| &q.graph));
    assert!(problems.is_empty(), "`{name}`:\n{}", problems.join("\n"));
    let text = out.queries.iter().map(|q| show_graph(&q.graph)).collect();
    (text, out.params)
}

#[track_caller]
fn assert_queries(m: &CompiledModule, expected: &[(&str, &str)]) {
    for (name, want) in expected {
        assert_eq!(query_text(m, name).0, [*want], "`{name}`");
    }
}

#[track_caller]
fn assert_plans(m: &CompiledModule, expected: &[(&str, &str)]) {
    for (name, want) in expected {
        let out = Interpreter::new(m, &MockRuntime)
            .eval_modify(name, vec![])
            .unwrap_or_else(|e| panic!("`{name}` failed: {e}"));
        let problems = audit_plan(m, &out.plan);
        assert!(problems.is_empty(), "`{name}`:\n{}", problems.join("\n"));
        assert_eq!(show_plan(&out.plan), *want, "`{name}`");
    }
}

fn scalar_param(n: i64) -> ParamValue<MockScalar> {
    ParamValue::Scalar(MockScalar::Int(n))
}

fn list_param(xs: &[Option<i64>]) -> ParamValue<MockScalar> {
    ParamValue::List(xs.iter().map(|x| x.map(MockScalar::Int)).collect())
}

/// Columns of `table` recorded in the module's footprint.
fn footprint(m: &CompiledModule, table: &str) -> Vec<String> {
    m.referenced_schema
        .tables
        .get(table)
        .map(|t| t.columns.keys().cloned().collect())
        .unwrap_or_default()
}

const ROW_TYPES: &str = r#"
type User = { id: int, name: string, active: bool, age: Maybe<int>, score: int };
type Order = { order_id: int, user_id: int, amount: int, note: Maybe<string> };
type NOrder = { order_id: Maybe<int>, user_id: Maybe<int>, amount: Maybe<int>, note: Maybe<string> };
type Arch = { id: int, name: string };
"#;

fn typed_module(src: &str) -> CompiledModule {
    module(&format!("{ROW_TYPES}{src}"))
}

// ---- Generics and coercions ----

#[test]
fn generic_scripts_instantiate_at_runtime() {
    let m = module(
        r#"
enum Opt<T> { Some(T), None }
fn or_else<T>(x: Maybe<T>, d: T) -> T { x ?? d }
fn has<T>(x: Maybe<T>) -> bool { match x { unknown => false, _ => true } }
fn wrap<T>(x: T) -> Maybe<T> { x }
fn map_opt<A, B>(o: Opt<A>, f: fn(A) -> B) -> Opt<B> {
    match o { Opt::Some(x) => Opt::Some(f(x)), Opt::None => Opt::None }
}
fn map<A, B>(xs: List<A>, f: fn(A) -> B) -> List<B> {
    var out: List<B> = [];
    for x in xs { out = append(out, f(x)); }
    out
}
fn fold<A, B>(xs: List<A>, z: B, f: fn(B, A) -> B) -> B {
    var acc = z;
    for x in xs { acc = f(acc, x); }
    acc
}
fn swap<T>(a: *T, b: *T) { let t = *a; *a = *b; *b = t; }

fn coalesce_unknown() -> int { or_else(unknown, 5) }
fn flat_maybe() -> bool { has(wrap((unknown : Maybe<int>))) }
fn present() -> bool { has(wrap(3)) }
fn enum_of_maybe() -> Opt<Maybe<int>> { map_opt(Opt::Some((unknown : Maybe<int>)), fn(x) -> x) }
fn enum_map() -> Opt<int> { map_opt(Opt::Some(2), fn(x) -> x + 1) }
fn map_capture() -> List<int> { let k = 10; map([1, 2], fn(x) -> x * k) }
fn map_widen() -> List<Maybe<int>> {
    map([1, 2], fn(x: int) -> Maybe<int> { if x == 1 { return unknown; } x })
}
fn fold_pairs() -> int { fold([1, 2, 3], 0, fn(a, x) -> a * 10 + x) }
fn swapped() -> (int, int) { var x = 1; var y = 2; swap(&x, &y); (x, y) }
"#,
    );
    assert_fns(
        &m,
        &[
            ("coalesce_unknown", "Int(5)"),
            ("flat_maybe", "Bool(false)"),
            ("present", "Bool(true)"),
            ("enum_of_maybe", "Some(unknown)"),
            ("enum_map", "Some(Int(3))"),
            ("map_capture", "[Int(10), Int(20)]"),
            ("map_widen", "[unknown, Int(2)]"),
            ("fold_pairs", "Int(123)"),
            ("swapped", "(Int(2), Int(1))"),
        ],
    );
}

#[test]
fn widening_reaches_values_params_and_plans() {
    let m = module(
        r#"
struct U<A> { id: int, name: string, active: bool, score: int, age: A }
fn list_widen() -> List<Maybe<int>> { if true { [1, 2] } else { [unknown] } }
fn lifted() -> Maybe<bool> { let a: Maybe<int> = 3; let b: Maybe<int> = unknown; a > 1 && b > 1 }
modify bulk() { users.insert([U { age: 4, id: 1, name: "a", active: true, score: 2 }]) }
modify bulk_maybe() {
    let xs: List<U<Maybe<int>>> = [U { id: 1, name: "a", active: true, score: 1, age: unknown }];
    users.insert(xs)
}
modify single() {
    let age: Maybe<int> = unknown;
    users.insert({ id: 1, name: "a", active: true, score: 1, age: age })
}
query callback() {
    let or_zero = \x: Maybe<int> -> x ?? 0;
    users.map(\u -> { a: or_zero(u.score), b: or_zero(u.age) })
}
"#,
    );
    assert_fns(
        &m,
        &[("list_widen", "[Int(1), Int(2)]"), ("lifted", "unknown")],
    );
    assert_plans(
        &m,
        &[
            (
                "bulk",
                "insert many (id, name, active, score, age) [[$0, $1, $2, $3, $4]]",
            ),
            (
                "bulk_maybe",
                "insert many (id, name, active, score, age) [[$0, $1, $2, $3, $4]]",
            ),
            (
                "single",
                r#"insert (id, name, active, score, age) [1, "a", true, 1, $0]"#,
            ),
        ],
    );
    assert_queries(
        &m,
        &[(
            "callback",
            "users.map(r1 -> {a: (r1.score ?? 0), b: (r1.age ?? 0)})",
        )],
    );
}

#[test]
fn generic_choice_works_for_staged_values() {
    let m = module(
        r#"
fn choose<T>(first: bool, a: T, b: T) -> T { if first { a } else { b } }
query rels() { choose(false, users.map(\u -> { u.id }), users.map(\u -> { id: u.score })) }
query callbacks() {
    let f = choose(false, \a: { id: int, name: string } -> a.id == 1, \a -> a.name == "x");
    archive.filter(\a -> f(a)).map(\a -> { a.id })
}
query first_rows() { let q = users.map(\u -> { u.id }); choose(true, q.first(), q.limit(9).first()) }
modify mods() {
    choose(false, archive.insert({ id: 1, name: "a" }), archive.insert({ id: 2, name: "b" }))
}
"#,
    );
    assert_queries(
        &m,
        &[
            ("rels", "users.map(r1 -> {id: r1.score})"),
            (
                "callbacks",
                r#"archive.filter(r2 -> (r2.name == "x")).map(r3 -> {id: r3.id})"#,
            ),
            ("first_rows", "users.map(r0 -> {id: r0.id}).limit(1)"),
        ],
    );
    assert_plans(&m, &[("mods", r#"insert (id, name) [2, "b"]"#)]);
}

// ---- Patterns ----

#[test]
fn compiled_patterns_select_and_bind() {
    let m = module(
        r#"
enum E { A, B(int, Maybe<int>), C { x: int, y: (int, string) }, D((int, int)) }
fn f(e: E) -> int {
    match e {
        E::A => 0,
        E::B(1, unknown) => 1,
        E::B(n, unknown) => n,
        E::B(_, m) => m ?? -1,
        E::C { x: 5, .. } => 5,
        E::C { y: (a, "z"), .. } => a,
        E::C { x, .. } => x,
        E::D((a, b)) => a - b,
    }
}
fn arms() -> List<int> {
    [
        f(E::A), f(E::B(1, unknown)), f(E::B(2, unknown)), f(E::B(2, (9 : Maybe<int>))),
        f(E::C { x: 5, y: (1, "a") }), f(E::C { x: 6, y: (8, "z") }), f(E::C { x: 6, y: (8, "q") }),
        f(E::D((9, 4))),
    ]
}
fn ctor_values() -> List<int> {
    let b = E::B;
    let d = E::D;
    let pair = (4, (6 : Maybe<int>));
    [f(b(pair)), f(E::B(pair)), f(b(3, unknown)), f(d((7, 3)))]
}
fn let_else_or() -> int {
    let E::B(a, _) | E::C { x: a, .. } = E::C { x: 11, y: (1, "") } else { return -1; };
    a
}
fn if_let_tuple_or() -> int {
    if let (E::B(a, _), 3) | (E::C { x: a, .. }, 4) = (E::B(12, unknown), 3) { a } else { 0 }
}
fn maybe_enum() -> (int, int) {
    let g = fn(m: Maybe<E>) -> int { if let E::B(a, _) = m { a } else { 0 } };
    (g(E::B(1, unknown)), g(unknown))
}
fn nested_maybe() -> int {
    let m: Maybe<(int, Maybe<int>)> = (1, unknown);
    match m { unknown => 0, (a, unknown) => a, (a, b) => a + (b ?? 100) }
}
fn literals() -> (int, int, int) {
    (match -3 { -3 => 1, _ => 0 }, match 1.5 { 1.5 => 1, _ => 0 }, match () { () => 1 })
}
fn let_else_maybe_literal() -> int {
    let m: Maybe<int> = 4;
    let unknown | 4 = m else { return 1; };
    2
}
"#,
    );
    assert_fns(
        &m,
        &[
            (
                "arms",
                "[Int(0), Int(1), Int(2), Int(9), Int(5), Int(8), Int(6), Int(5)]",
            ),
            ("ctor_values", "[Int(6), Int(6), Int(3), Int(4)]"),
            ("let_else_or", "Int(11)"),
            ("if_let_tuple_or", "Int(12)"),
            ("maybe_enum", "(Int(1), Int(0))"),
            ("nested_maybe", "Int(1)"),
            ("literals", "(Int(1), Int(1), Int(1))"),
            ("let_else_maybe_literal", "Int(2)"),
        ],
    );
}

#[test]
fn guards_recursion_and_shadowing_keep_bindings_separate() {
    let m = module(
        r#"
enum T { Leaf(int), Node(T, T) }
fn sum(t: T) -> int {
    match t {
        T::Leaf(n) => n,
        T::Node(l, r) => { let a = sum(l); let b = sum(r); a * 10 + b }
    }
}
fn depth(t: T) -> int {
    match t {
        T::Leaf(_) => 1,
        T::Node(l, r) if depth(l) >= depth(r) => depth(l) + 1,
        T::Node(_, r) => depth(r) + 1,
    }
}
fn trees() -> (int, int) {
    let leaf = T::Leaf;
    (sum(T::Node(T::Node(leaf(1), leaf(2)), leaf(3))), depth(T::Node(leaf(1), T::Node(leaf(2), leaf(3)))))
}
fn guard_shadow() -> int {
    let x = 1;
    match (3, 4) { (x, y) if x > 5 => x, (y, x) => x * 10 + y }
}
fn if_let_shadow() -> int { let x = 1; if let x = (unknown : Maybe<int>) { x } else { x } }
fn closure_before_shadow() -> (int, int) { let x = 1; let f = fn() -> x; let x = 2; (f(), x) }
fn loop_shadow() -> (int, int) {
    let x = 7;
    var t = 0;
    for x in [1, 2] { let x = x * 10; t = t + x; }
    (x, t)
}
query row_shadow() {
    let id = 5;
    let u = 6;
    users.filter(\u -> u.id == id).filter(\r -> r.id == u).map(\id -> { id: id.id })
}
"#,
    );
    assert_fns(
        &m,
        &[
            ("trees", "(Int(123), Int(3))"),
            ("guard_shadow", "Int(43)"),
            ("if_let_shadow", "Int(1)"),
            ("closure_before_shadow", "(Int(1), Int(2))"),
            ("loop_shadow", "(Int(7), Int(30))"),
        ],
    );
    let (text, params) = query_text(&m, "row_shadow");
    assert_eq!(
        text,
        ["users.filter(r0 -> (r0.id == $0)).filter(r1 -> (r1.id == $1)).map(r2 -> {id: r2.id})"]
    );
    assert_eq!(params, [scalar_param(5), scalar_param(6)]);
}

#[test]
fn destructured_parameters_and_pair_arguments() {
    let m = module(
        r#"
struct S { x: int, y: Maybe<int> }
fn f((a, b): (int, int), S { x, y }: S, _: int) -> int { a * 100 + b * 10 + x + (y ?? 0) }
fn direct() -> int { f((1, 2), S { x: 3, y: unknown }, 9) }
fn lambda() -> int { let g = fn(S { x, .. }: S, (p, _): (int, int)) -> x + p; g(S { x: 1, y: 2 }, (10, 20)) }
fn for_pattern() -> int {
    var s = 0;
    for (i, S { x, .. }) in [(1, S { x: 5, y: 1 }), (2, S { x: 6, y: 1 })] { s = s * 100 + i * 10 + x; }
    s
}
fn var_pattern() -> int { var (a, S { x, y: _ }) = (1, S { x: 3, y: 4 }); a = 10; x = x + 1; a + x }
fn sub(a: int, b: int) -> int { a - b }
fn apply(f: fn(int, int) -> int, p: (int, int)) -> int { f(p) }
fn one((x,): (int,)) -> int { x }
fn pairs() -> List<int> {
    let first = fn(p: (int, int)) -> p.0;
    let split = fn((a, b): (int, int)) -> a * b;
    [apply(sub, (9, 2)), apply(first, (9, 2)), apply(split, (9, 2)), one((4,))]
}
fn builtins_as_values() -> (int, int) { let n = len; let add = append; (n([1, 2]), n(add([1], 2))) }
"#,
    );
    assert_fns(
        &m,
        &[
            ("direct", "Int(123)"),
            ("lambda", "Int(11)"),
            ("for_pattern", "Int(1526)"),
            ("var_pattern", "Int(14)"),
            ("pairs", "[Int(7), Int(9), Int(18), Int(4)]"),
            ("builtins_as_values", "(Int(2), Int(2))"),
        ],
    );
}

// ---- Pointers and closures ----

#[test]
fn pointers_alias_through_compiled_places() {
    let m = module(
        r#"
struct In { v: int, w: int }
struct Out { i: In, p: Maybe<int>, l: List<int> }
struct Node { val: int, next: Maybe<*Node> }
struct Holder { p: *int }
fn out() -> Out { Out { i: In { v: 1, w: 2 }, p: unknown, l: [] } }
fn mk(n: int) -> *In { var x = In { v: n, w: 0 }; &x }
fn walk(n: int, p: *int) -> int { if n == 0 { return *p; } var x = *p + n; walk(n - 1, &x) }
fn up(n: int) -> int { var x = n; let p = &x; if n > 0 { let r = up(n - 1); *p = *p + r; } x }

fn interior_survives_overwrite() -> (int, int) {
    var o = out();
    let q = &o.i;
    let r = &q.v;
    *r = 9;
    let copy = o;
    *q = In { v: 5, w: 6 };
    (*r, copy.i.v)
}
fn interior_fields() -> (int, int, bool) {
    var o = out();
    let p = &o.p;
    let l = &o.l;
    *p = 4;
    *l = append(*l, 3);
    let i = &o.i;
    (o.p ?? 0, len(o.l), &i.v == &o.i.v)
}
fn reseat() -> int { var x = 1; var y = 2; var p = &x; let pp = &p; *pp = &y; *p = 50; x * 1000 + y }
fn pattern_vars() -> int {
    var (a, b) = (1, 2);
    var In { v, .. } = In { v: 3, w: 4 };
    let p = &a;
    let q = &v;
    *p = 10;
    *q = 30;
    a + b + v
}
fn fresh_cells() -> int {
    var ps: List<*int> = [];
    var i = 0;
    while i < 3 { var x = i; ps = append(ps, &x); i = i + 1; }
    for p in ps { *p = *p + 100; }
    var s = 0;
    for p in ps { s = s * 1000 + *p; }
    s
}
fn frames() -> (int, int, int) { let a = mk(1); let b = mk(2); a.v = 10; (a.v + b.v, walk(4, &0), up(3)) }
fn linked() -> int {
    var head: Maybe<*Node> = unknown;
    for i in [1, 2, 3] { head = &Node { val: i, next: head }; }
    var s = 0;
    var cur = head;
    while !is_unknown(cur) { let n = cur else { return -1; }; s = s * 10 + n.val; cur = n.next; }
    s
}
fn field_pointer() -> int { var x = 1; let h = Holder { p: &x }; let copy = h; *copy.p = 7; *(h.p) + x }
"#,
    );
    assert_fns(
        &m,
        &[
            ("interior_survives_overwrite", "(Int(5), Int(9))"),
            ("interior_fields", "(Int(4), Int(1), Bool(true))"),
            ("reseat", "Int(1050)"),
            ("pattern_vars", "Int(42)"),
            ("fresh_cells", "Int(100101102)"),
            ("frames", "(Int(12), Int(10), Int(6))"),
            ("linked", "Int(321)"),
            ("field_pointer", "Int(14)"),
        ],
    );
}

#[test]
fn closures_capture_every_kind_of_reference() {
    let m = module(
        r#"
struct S { a: int, b: int }
fn in_loop() -> int { let k = 2; let f = fn(xs: List<int>) -> int { var s = 0; for x in xs { s = s + x * k; } s }; f([1, 2, 3]) }
fn in_match_guard() -> int {
    let k = 2;
    let f = fn(m: Maybe<int>) -> int { match m { unknown => k, n if n > k => n, n => n + k } };
    f(1) * 100 + f(5) * 10 + f(unknown)
}
fn in_let_pattern() -> int { let s = S { a: 1, b: 2 }; let f = fn() -> { let S { a, b } = s; a * 10 + b }; f() }
fn in_pointer_write() -> int { var s = S { a: 1, b: 2 }; let p = &s; let q = &s.b; let f = fn() -> { p.a = p.a + 10; *q = 7; }; f(); s.a + s.b }
fn per_iteration() -> int {
    var fs: List<fn() -> int> = [];
    for i in [1, 2, 3] { fs = append(fs, fn() -> i * 10); }
    var t = 0;
    for f in fs { t = t * 100 + f(); }
    t
}
fn escaped_by_value() -> int { var x = 1; let p = &x; let f = fn() -> x; *p = 2; f() * 10 + x }
fn returned() -> int { let add = fn(a: int) -> (fn(int) -> int) { fn(b: int) -> a * 10 + b }; add(1)(2) }
fn early_return() -> int { let k = 5; let f = fn(a: int) -> int { if a == 0 { return k; } a }; f(0) * 10 + f(1) }
fn list_and_in() -> bool { let k = 5; let xs = [5]; let f = fn() -> k in xs; f() }
"#,
    );
    assert_fns(
        &m,
        &[
            ("in_loop", "Int(12)"),
            ("in_match_guard", "Int(352)"),
            ("in_let_pattern", "Int(12)"),
            ("in_pointer_write", "Int(18)"),
            ("per_iteration", "Int(102030)"),
            ("escaped_by_value", "Int(12)"),
            ("returned", "Int(12)"),
            ("early_return", "Int(51)"),
            ("list_and_in", "Bool(true)"),
        ],
    );
}

#[test]
fn closures_capture_values_used_only_inside_query_callbacks() {
    let m = module(
        r#"
query scalar() { let x = 3; let f = fn(q: typeof(users)) -> q.filter(\u -> u.id == x); f(users).map(\u -> { u.id }) }
query list() { let xs = [1, 2]; let f = fn(q: typeof(users)) -> q.filter(\u -> u.id in xs); f(users).map(\u -> { u.id }) }
query callback() { let p = \u -> u.id > 3; let f = fn(q: typeof(users)) -> q.filter(\u -> !p(u)); f(users).map(\u -> { u.id }) }
query pointer() {
    var x = 3;
    let p = &x;
    let f = fn(q: typeof(users)) -> q.filter(\u -> u.id == *p);
    *p = 9;
    f(users).map(\u -> { u.id })
}
query grouped() {
    let x = 3;
    let f = fn(q: typeof(orders)) -> q.group_by(:user_id, \o -> { user_id: o.user_id, k: x });
    f(orders).map(\r -> { r.k })
}
query windowed() {
    let x = 3;
    let f = fn(q: typeof(orders)) -> q.window(sort(:order_id), \o -> { l: lag(o.amount, 1, x) });
    f(orders).map(\r -> { r.l })
}
query bounds() { let x = 3; let f = fn(n: int) -> orders.limit(x).offset(n); f(2).map(\o -> { o.order_id }) }
modify insert() { let x = 3; let f = fn() -> archive.insert({ id: x, name: "z" }); f() }
modify update() { let x = 3; let f = fn() -> users.filter(\u -> u.id == x).update(\u -> u { score: x }); f() }
modify upsert() {
    let x = 3;
    let f = fn() -> archive.insert({ id: 1, name: "z" }).on_conflict(:id, \(a, b) -> a { id: b.id + x });
    f()
}
"#,
    );
    let users = |params, text| {
        (
            vec![format!("users.filter({text}).map(r1 -> {{id: r1.id}})")],
            params,
        )
    };
    assert_eq!(
        query_text(&m, "scalar"),
        users(vec![scalar_param(3)], "r0 -> (r0.id == $0)")
    );
    assert_eq!(
        query_text(&m, "list"),
        users(vec![list_param(&[Some(1), Some(2)])], "r0 -> r0.id in $0")
    );
    assert_eq!(
        query_text(&m, "pointer"),
        users(vec![scalar_param(9)], "r0 -> (r0.id == $0)")
    );
    assert_queries(
        &m,
        &[
            (
                "callback",
                "users.filter(r1 -> !((r1.id > 3))).map(r2 -> {id: r2.id})",
            ),
            (
                "grouped",
                r#"orders.group_by(["user_id"], r0 -> {user_id: r0.user_id, k: $0}).map(r1 -> {k: r1.k})"#,
            ),
            (
                "windowed",
                "orders.window([], r0 -> {l: Lag(r0.amount, 1, $0)}).map(r1 -> {l: r1.l})",
            ),
            (
                "bounds",
                "orders.limit(3).offset(2).map(r0 -> {order_id: r0.order_id})",
            ),
        ],
    );
    assert_plans(
        &m,
        &[
            ("insert", r#"insert (id, name) [$0, "z"]"#),
            ("update", "update r1 set score=$1 where r0: (r0.id == $0)"),
            (
                "upsert",
                r#"insert (id, name) [1, "z"] on conflict (id) (r0, r1) set id=(r1.id + $0)"#,
            ),
        ],
    );
}

#[test]
fn capture_paths_snapshot_through_pointers_structs_and_tuples() {
    let m = module(
        r#"
struct O { min: Maybe<int>, ids: List<int>, sub: (int, List<string>) }
query q() {
    var o = O { min: 3, ids: [1], sub: (7, ["a"]) };
    let p = &o;
    let q1 = users.filter(\u -> u.id > p.min && u.id in p.ids && u.score == p.sub.0 && u.name in o.sub.1);
    o.ids = [2, 3];
    p.min = unknown;
    q1.filter(\u -> u.age == p.min && u.id in o.ids).map(\u -> { u.id })
}
query nullable_list() { let xs: List<Maybe<int>> = [1, unknown]; users.filter(\u -> u.age in xs).map(\u -> { u.id }) }
"#,
    );
    let (text, params) = query_text(&m, "q");
    assert_eq!(
        text,
        [
            "users.filter(r0 -> ((((r0.id > $0) && r0.id in $1) && (r0.score == $2)) && r0.name in $3))\
          .filter(r1 -> ((r1.age == $4) && r1.id in $5)).map(r2 -> {id: r2.id})"
        ]
    );
    assert_eq!(
        params,
        [
            scalar_param(3),
            list_param(&[Some(1)]),
            scalar_param(7),
            ParamValue::List(vec![Some(MockScalar::Str("a".into()))]),
            ParamValue::Unknown,
            list_param(&[Some(2), Some(3)]),
        ]
    );
    assert_eq!(
        query_text(&m, "nullable_list").1,
        [list_param(&[Some(1), None])]
    );
}

// ---- Callback substitution and relational operations ----

#[test]
fn record_callbacks_compose_by_substitution() {
    let m = module(
        r#"
type P = { id: int, score: int };
fn ps() -> rel P { users.map(\u -> { u.id, u.score }) }
query swap() {
    let f = \u: P -> u { id => score, score => id };
    let id = \u: P -> u.id;
    ps().map(\u -> { once: id(f(u)), twice: id(f(f(u))) })
}
query over_literal() { let id = \u: P -> u.id; users.map(\u -> { x: id({ id: u.score, score: u.id }) }) }
query over_update() { let s = \u: P -> u.score; ps().map(\u -> { x: s(u { id: u.score, score: u.id }) }) }
query over_removal() { let id = \u: P -> u.id; users.map(\u -> { x: id(u { -name, -active, -age }) }) }
query updated_result() {
    let f = \u: P -> { a: u.id, b: u.score };
    ps().map(\u -> f(u) { c: 3, -a }).map(\r -> { r.b, r.c })
}
query repeated() { let inc = \x: int -> x + 1; users.map(\u -> { a: inc(inc(inc(u.id))) }) }
"#,
    );
    let ps = "users.map(r2 -> {id: r2.id, score: r2.score})";
    let ps1 = "users.map(r1 -> {id: r1.id, score: r1.score})";
    assert_queries(
        &m,
        &[
            (
                "swap",
                &format!("{ps}.map(r3 -> {{once: r3.score, twice: r3.id}})"),
            ),
            ("over_literal", "users.map(r1 -> {x: r1.score})"),
            ("over_update", &format!("{ps1}.map(r2 -> {{x: r2.id}})")),
            ("over_removal", "users.map(r1 -> {x: r1.id})"),
            (
                "updated_result",
                &format!(
                    "{ps1}.map(r2 -> {{a: r2.id, b: r2.score}}{{c: 3; -[\"a\"]; []}}).map(r3 -> {{b: r3.b, c: r3.c}})"
                ),
            ),
            ("repeated", "users.map(r1 -> {a: (((r1.id + 1) + 1) + 1)})"),
        ],
    );
}

#[test]
fn aggregate_and_window_projections_accept_callbacks_and_captures() {
    let m = typed_module(
        r#"
query grouped() {
    let amount = \o: Order -> o.amount;
    let dbl = \x: int -> x * 2;
    orders.group_by(:user_id, \o -> {
        user_id: o.user_id, s: sum(amount(o)), d: dbl(sum(o.amount) ?? 0), c: count_distinct(dbl(o.amount)),
    })
}
query captured() {
    let lim = 3;
    orders.group_by(:user_id, \o -> { user_id: o.user_id, x: if count() > lim { max(o.amount) } else { unknown } })
}
query group_record() {
    let f = \(k, c) -> { k: k, c: c };
    orders.group_by(:user_id, \o -> f(o.user_id, count())).map(\r -> { r.k, r.c })
}
query aggregated() { orders.aggregate(\o -> { a: avg(o.amount), s: sum(cast(o.amount, float64)), n: count(o.note) }) }
query windowed() {
    let amount = \o: Order -> o.amount;
    let k = 2;
    orders.window(partition(:user_id), sort(:order_id), rows(@-1..=@), \o -> { id: o.order_id, r: sum(amount(o) * k), n: row_number() + k })
}
query window_update() {
    let add = \o: Order -> o { x: o.amount };
    orders.window(sort(:order_id), \o -> add(o) { rn: rank() }).map(\o -> { o.x, o.rn })
}
"#,
    );
    assert_queries(
        &m,
        &[
            (
                "grouped",
                r#"orders.group_by(["user_id"], r2 -> {user_id: r2.user_id, s: Sum(r2.amount), d: ((Sum(r2.amount) ?? 0) * 2), c: CountDistinct((r2.amount * 2))})"#,
            ),
            (
                "captured",
                r#"orders.group_by(["user_id"], r0 -> {user_id: r0.user_id, x: if (CountAll() > $0) {Max(r0.amount)} else {unknown}})"#,
            ),
            (
                "group_record",
                r#"orders.group_by(["user_id"], r2 -> {k: r2.user_id, c: CountAll()}).map(r3 -> {k: r3.k, c: r3.c})"#,
            ),
            (
                "aggregated",
                "orders.aggregate(r0 -> {a: Avg(r0.amount), s: Sum(cast(r0.amount, float64)), n: Count(r0.note)})",
            ),
            (
                "windowed",
                r#"orders.window(["user_id"], r1 -> {id: r1.order_id, r: Sum((r1.amount * $0)), n: (RowNumber() + $0)})"#,
            ),
            (
                "window_update",
                "orders.window([], r1 -> r1{x: r1.amount; -[]; []}{rn: Rank(); -[]; []}).map(r2 -> {x: r2.x, rn: r2.rn})",
            ),
        ],
    );
}

#[test]
fn joins_align_rows_for_every_callback_shape() {
    let m = typed_module(
        r#"
query wildcard_pred() { users.inner_join(orders, \_ -> true, \(u, o) -> { u.id, o.amount }) }
query wildcard_side() { users.inner_join(orders, \(u, _) -> u.active, \(_, o) -> { o.amount }) }
query wildcard_proj() { users.inner_join(orders, \(u, o) -> u.id == o.user_id, \_ -> { a: 1 }) }
query cross() { users.cross_join(orders, \(u, o) -> { u.id, o.amount }) }
query captured_pred() { let p = \(u, o) -> u.id == o.user_id; users.right_join(orders, p, \(u, o) -> { u.id, o.amount }) }
query captured_proj() {
    let proj = \(u, o): (User, NOrder) -> { id: u.id, a: o.amount ?? 0 };
    users.left_join(orders, \(u, o) -> u.id == o.user_id, proj)
}
query nested_pred() {
    let p = \(u, o): (User, Order) -> u.id == o.user_id;
    users.outer_join(orders, \(u, o) -> p(u, o) && o.amount > 3, \(u, o) -> { id: u.id ?? o.user_id, a: o.amount })
}
query self_join() {
    let q = archive.filter(\a -> a.id > 1);
    q.inner_join(q, \(x, y) -> x.id == y.id, \(x, y) -> { x.id, n: y.name })
}
query merged() {
    let a = archive.map(\a -> { a.id, a.name });
    let s = users.map(\u -> { u.id, u.score });
    a.outer_join(s, \(x, y) -> (y.id == x.id) && y.score > 3).filter(\r -> r.id == 1)
}
query semi() {
    let p = \r: { id: int } -> r.id > 3;
    let q = archive.map(\a -> { a.id });
    q.exclude_join(q.filter(p), \(a, b) -> p(a) && p(b)).map(\r -> { r.id })
}
"#,
    );
    let arch = "archive.filter(r0 -> (r0.id > 1))";
    assert_queries(
        &m,
        &[
            (
                "wildcard_pred",
                "users.InnerJoin(orders, (r2, r3) -> true, {id: r2.id, amount: r3.amount}, keys=[])",
            ),
            (
                "wildcard_side",
                "users.InnerJoin(orders, (r0, r1) -> r0.active, {amount: r1.amount}, keys=[])",
            ),
            (
                "wildcard_proj",
                "users.InnerJoin(orders, (r0, r1) -> (r0.id == r1.user_id), {a: 1}, keys=[])",
            ),
            (
                "cross",
                "users.CrossJoin(orders, (r0, r1) -> , {id: r0.id, amount: r1.amount}, keys=[])",
            ),
            (
                "captured_pred",
                "users.RightJoin(orders, (r0, r1) -> (r0.id == r1.user_id), {id: r0.id, amount: r1.amount}, keys=[])",
            ),
            (
                "captured_proj",
                "users.LeftJoin(orders, (r2, r3) -> (r2.id == r3.user_id), {id: r2.id, a: (r3.amount ?? 0)}, keys=[])",
            ),
            (
                "nested_pred",
                "users.OuterJoin(orders, (r2, r3) -> ((r2.id == r3.user_id) && (r3.amount > 3)), {id: (r2.id ?? r3.user_id), a: r3.amount}, keys=[])",
            ),
            (
                "self_join",
                &format!(
                    "{arch}.InnerJoin({arch}, (r1, r2) -> (r1.id == r2.id), {{id: r1.id, n: r2.name}}, keys=[])"
                ),
            ),
            (
                "merged",
                "archive.map(r0 -> {id: r0.id, name: r0.name}).OuterJoin(users.map(r1 -> {id: r1.id, score: r1.score}), \
                 (r2, r3) -> ((r3.id == r2.id) && (r3.score > 3)), , keys=[\"id\"]).filter(r4 -> (r4.id == 1))",
            ),
            (
                "semi",
                "archive.map(r1 -> {id: r1.id}).ExcludeJoin(archive.map(r1 -> {id: r1.id}).filter(r0 -> (r0.id > 3)), \
                 (r2, r3) -> ((r2.id > 3) && (r3.id > 3)), , keys=[]).map(r4 -> {id: r4.id})",
            ),
        ],
    );
}

#[test]
fn cast_agrees_between_script_and_query_phases() {
    let m = module(
        r#"
type Id = int64;
fn alias() -> Id { cast(7, Id) + cast(1, Id) }
fn unknown_stays() -> Maybe<string> { cast((unknown : Maybe<int>), string) }
fn maybe_value() -> Maybe<string> { cast((5 : Maybe<int>), string) }
fn text_to_int() -> int { cast("42", int) }
fn bad_text() -> int { cast("x", int) }
fn cast_in_list() -> bool { cast(5, int64) in [cast(5, int64)] }
query q() {
    let x = cast(5, string);
    let text = \u -> cast(u.id, string);
    users.filter(\u -> text(u) == x).map(\u -> { id: cast(u.id, int64), age: cast(u.age, string) })
}
"#,
    );
    assert_fns(
        &m,
        &[
            ("alias", "Int(8)"),
            ("unknown_stays", "unknown"),
            ("maybe_value", "Str(\"5\")"),
            ("text_to_int", "Int(42)"),
            ("cast_in_list", "Bool(true)"),
        ],
    );
    assert!(matches!(
        eval_fn(&m, "bad_text"),
        Err(RuntimeError::HostError(_))
    ));
    let (text, params) = query_text(&m, "q");
    assert_eq!(
        text,
        [
            "users.filter(r1 -> (cast(r1.id, string) == $0)).map(r2 -> {id: cast(r2.id, int64), age: cast(r2.age, string)})"
        ]
    );
    assert_eq!(params, [ParamValue::Scalar(MockScalar::Str("5".into()))]);
}

// ---- Modification plans ----

#[test]
fn updater_composition_reads_original_columns() {
    let m = typed_module(
        r#"
modify chained() {
    let a = \u: User -> u { score: u.score + 1 };
    let b = \u: User -> u { id: u.score };
    users.filter(\u -> u.id == 1).update(\u -> b(a(u)))
}
modify dynamic() {
    var f = \u: User -> u;
    if true { let prev = f; f = \u -> prev(u) { score: 1 }; }
    if true { let prev = f; f = \u -> prev(u) { name: "x", score: u.score + 5 }; }
    users.filter(\_ -> true).update(f)
}
modify scalar_callback() {
    let k = 3;
    let inc = \x: int -> x + k;
    users.filter(\u -> inc(u.id) == 1).update(\u -> u { score: inc(inc(u.score)) })
}
modify returning() { let id = \u: User -> { u.id }; users.filter(\u -> u.active).delete().returning(id) }
"#,
    );
    assert_plans(
        &m,
        &[
            (
                "chained",
                "update r3 set id=(r3.score + 1), score=(r3.score + 1) where r2: (r2.id == 1)",
            ),
            (
                "dynamic",
                r#"update r2 set name="x", score=(r2.score + 5) where r3: true"#,
            ),
            (
                "scalar_callback",
                "update r2 set score=((r2.score + $0) + $0) where r1: ((r1.id + $0) == 1)",
            ),
            (
                "returning",
                "delete where r1: r1.active returning r0 -> {id: r0.id}",
            ),
        ],
    );
}

#[test]
fn joined_modifications_align_target_and_source_rows() {
    let m = typed_module(
        r#"
modify composed() {
    let f = \(u, o): (User, Order) -> u { score: o.amount };
    let g = \(u, o): (User, Order) -> f(u, o) { name: o.note ?? u.name };
    users.update_from_join(orders, \(u, o) -> u.id == o.user_id, g)
}
modify filtered() {
    users.filter_join(orders, \(u, o) -> u.id == o.user_id)
        .update_from_join(orders, \(x, y) -> x.id == y.user_id, \(a, b) -> a { score: b.amount })
        .returning(\u -> { u.id })
}
modify aggregated() {
    users.update_from_join(
        orders.group_by(:user_id, \o -> { user_id: o.user_id, t: sum(o.amount) }),
        \(u, s) -> u.id == s.user_id,
        \(u, s) -> u { score: s.t ?? 0 },
    )
}
modify self_source() { users.update_from_join(users, \(u, s) -> u.id == s.score, \(u, s) -> u { score: s.id }) }
modify wildcard() { users.update_from_join(orders, \_ -> true, \(u, _) -> u { score: 1 }) }
modify semi_and_anti() {
    let p = \(u, o): (User, Order) -> u.id == o.user_id;
    users.filter(\u -> u.active).filter_join(orders, p).exclude_join(orders.filter(\o -> o.amount > 5), \(u, o) -> !p(u, o)).delete()
}
"#,
    );
    assert_plans(
        &m,
        &[
            (
                "composed",
                "update r4 set name=(r5.note ?? r4.name), score=r5.amount from orders as r5 on (r4.id == r5.user_id)",
            ),
            (
                "filtered",
                "update r2 set score=r3.amount from orders as r3 on (r2.id == r3.user_id) \
                 where exists(orders, (r0, r1) -> (r0.id == r1.user_id)) returning r6 -> {id: r6.id}",
            ),
            (
                "aggregated",
                r#"update r1 set score=(r2.t ?? 0) from orders.group_by(["user_id"], r0 -> {user_id: r0.user_id, t: Sum(r0.amount)}) as r2 on (r1.id == r2.user_id)"#,
            ),
            (
                "self_source",
                "update r0 set score=r1.id from users as r1 on (r0.id == r1.score)",
            ),
            (
                "wildcard",
                "update r2 set score=1 from orders as r3 on true",
            ),
            (
                "semi_and_anti",
                "delete where r2: r2.active and exists(orders, (r0, r1) -> (r0.id == r1.user_id)) \
                 and not exists(orders.filter(r3 -> (r3.amount > 5)), (r4, r5) -> !((r4.id == r5.user_id)))",
            ),
        ],
    );
}

#[test]
fn insert_sources_and_conflict_clauses_lower_to_plans() {
    let m = typed_module(
        r#"
struct A { id: int, name: string }
struct G<T> { id: T, name: string }
fn same<T>(xs: List<T>) -> List<T> { xs }
modify bulk() {
    let take = \(e, x): (Arch, Arch) -> e { name: x.name };
    archive.insert([A { id: 1, name: "a" }, A { id: 2, name: "b" }]).on_conflict(:id, \(e, x) -> take(e, x))
}
modify bulk_empty() { let xs: List<A> = []; archive.insert(xs).on_conflict(:id) }
modify bulk_generic() { archive.insert(same([G { id: 1, name: "q" }])) }
modify from_rel() {
    archive.insert(users.map(\u -> { u.id, u.name })).on_conflict(:id, \(e, x) -> e { name: x.name }).returning(\a -> { a.id })
}
modify captured() {
    let k = "z";
    archive.insert({ id: 1, name: k }).on_conflict(:id, \(e, x) -> e { name: if e.name == k { x.name } else { k } })
}
modify dynamic_noop() { let f = \(e, x): (Arch, Arch) -> e; archive.insert({ id: 1, name: "a" }).on_conflict(:id, f) }
modify callbacks() { let five = \() -> 5; let name = \_ -> "n"; archive.insert({ id: five(), name: name(3) }) }
modify shorthand() { let p = &A { id: 4, name: "z" }; let t = archive; t.insert({ p.id, p.name }) }
modify values() { let m = archive.insert({ id: 1, name: "a" }); let n = m.on_conflict(:id); n.returning(\a -> { a.id }) }
"#,
    );
    assert_plans(
        &m,
        &[
            (
                "bulk",
                "insert many (id, name) [[$0, $1], [$2, $3]] on conflict (id) (r2, r3) set name=r3.name",
            ),
            (
                "bulk_empty",
                "insert many (id, name) [] on conflict (id) do nothing",
            ),
            ("bulk_generic", "insert many (id, name) [[$0, $1]]"),
            (
                "from_rel",
                "insert (id, name) users.map(r0 -> {id: r0.id, name: r0.name}) on conflict (id) (r1, r2) set name=r2.name returning r3 -> {id: r3.id}",
            ),
            (
                "captured",
                "insert (id, name) [1, $0] on conflict (id) (r0, r1) set name=if (r0.name == $1) {r1.name} else {$1}",
            ),
            (
                "dynamic_noop",
                r#"insert (id, name) [1, "a"] on conflict (id) (r0, r1) set "#,
            ),
            ("callbacks", r#"insert (id, name) [5, "n"]"#),
            ("shorthand", "insert (id, name) [$0, $1]"),
            (
                "values",
                r#"insert (id, name) [1, "a"] on conflict (id) do nothing returning r0 -> {id: r0.id}"#,
            ),
        ],
    );
}

// ---- Composite results ----

#[test]
fn composite_results_order_slots_by_declaration() {
    let m = module(
        r#"
struct Page { b: rel { id: int }, a: First<{ id: int }>, e: Ev, m: Maybe<One<{ id: int }>>, l: List<rel { id: int }> }
enum Ev { X { z: rel { id: int }, a: rel { id: int } }, Y(rel { id: int }, int), N }
fn ids(n: int) -> rel { id: int } { users.filter(\u -> u.id == n).map(\u -> { u.id }) }
query page() {
    let k = ids(9);
    Page { l: [ids(1), k], m: k.one(), e: Ev::X { a: ids(2), z: ids(3) }, a: ids(4).first(), b: k }
}
query absent() -> Maybe<First<{ id: int }>> { if true { return unknown; } ids(1).first() }
query ctor() -> Ev { let c = Ev::Y; c(ids(1), 2) }
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime);
    let out = interp.eval_query_value("page", vec![]).unwrap();
    let filter_param = |i: usize| {
        let text = show_graph(&out.queries[i].graph);
        let idx: usize = text.split('$').nth(1).unwrap()[..1].parse().unwrap();
        out.params[idx].clone()
    };
    let seen: Vec<_> = (0..7)
        .map(|i| (out.queries[i].cardinality, filter_param(i)))
        .collect();
    use RowCardinality::{Many, One, Optional};
    assert_eq!(out.queries.len(), 7);
    assert_eq!(
        seen,
        [
            (Many, scalar_param(9)),
            (Optional, scalar_param(4)),
            (Many, scalar_param(3)),
            (Many, scalar_param(2)),
            (One, scalar_param(9)),
            (Many, scalar_param(1)),
            (Many, scalar_param(9)),
        ]
    );
    assert!(audit_graphs(&m, out.queries.iter().map(|q| &q.graph)).is_empty());

    let absent = interp.eval_query_value("absent", vec![]).unwrap();
    assert_eq!(
        (absent.template, absent.queries.len()),
        (ResultTemplate::Unknown, 0)
    );
    let ResultTemplate::Enum {
        variant, payload, ..
    } = interp.eval_query_value("ctor", vec![]).unwrap().template
    else {
        panic!("expected enum template");
    };
    assert_eq!(variant, "Y");
    let two = ResultTemplate::Scalar(MockScalar::Int(2));
    assert_eq!(
        payload,
        EnumTemplatePayload::Tuple(vec![ResultTemplate::Query(0), two])
    );
}

// ---- Suites ----

const SUITE_TYPES: &str = r#"import schema::*;
struct Page { rows: rel { id: int }, top: First<{ id: int }>, only: One<{ id: int }>, ev: Ev, inner: Maybe<Inner>, list: List<Inner>, n: int }
struct Inner { xs: rel { id: int }, tag: string }
struct Wrap<T> { v: T, n: int }
enum Ev { X { z: rel { id: int }, k: int }, Y(First<{ id: int }>, int), N }
enum Opt<T> { Some(T), None }
fn ids(n: int) -> rel { id: int } { users.filter(\u -> u.score == n).map(\u -> { u.id }) }
fn plus(a: int) -> int { a + 1 }
query page(n: int) -> Page {
    Page {
        n: n,
        rows: ids(n),
        top: ids(n + 1).first(),
        only: ids(3).one(),
        ev: if n == 1 { Ev::X { z: ids(2), k: 7 } } else { Ev::Y(ids(2).first(), 8) },
        inner: Inner { xs: ids(1), tag: "m" },
        list: [Inner { xs: ids(2), tag: "p" }, Inner { xs: ids(9), tag: "q" }],
    }
}
query wrapped() -> Opt<Wrap<rel { id: int }>> { Opt::Some(Wrap { v: ids(1), n: 1 }) }
query events() -> List<(Ev, int)> { [(Ev::X { z: ids(1), k: 1 }, 1), (Ev::N, 2)] }
query pair(p: (int, int), _: int, b: Maybe<int>) -> int { p.0 * 10 + p.1 + (b ?? 100) }
modify add(i: int) { archive.insert({ id: i, name: "n" }) }
modify remove() { archive.filter(\a -> a.id > 1).delete().returning(\a -> { a.id, nm: a.name }) }
query archived() { archive.map(\a -> { a.id }) }
"#;

const SUITE_DB: &str = r#"
    db base { users {
        { id: 10, name: "a", active: true, score: 1 },
        { id: 20, name: "b", active: true, score: 2 },
        { id: 30, name: "c", active: false, age: 4, score: plus(2) },
    } }
"#;

#[track_caller]
fn assert_suite(body: &str, expected_cases: usize) {
    let src = format!("{SUITE_TYPES}suite s {{ {SUITE_DB} {body} }}");
    let plan = compile_plan(&src, &[]).unwrap_or_else(|e| panic!("compile failed:\n{e}"));
    let results = run_suites(&plan);
    assert_eq!(results.len(), expected_cases);
    for (name, res) in results {
        assert_eq!(res, Ok(()), "test `{name}`");
    }
}

#[test]
fn suite_materializes_nested_nominal_values() {
    assert_suite(
        r#"
    test fields() using base {
        let p = page(1);
        assert_eq(p.rows, [{ id: 10 }]);
        assert_eq(p.top, { id: 20 });
        assert_eq(p.only.id, 30);
        for i in p.list { if i.tag == "p" { assert_eq(i.xs, [{ id: 20 }]); } else { assert(is_empty(i.xs)); } }
        let inner = p.inner else { assert(false); return; };
        assert_eq(inner, Inner { xs: [{ id: 10 }], tag: "m" });
    }
    test whole_value() using base {
        assert_eq(page(1), Page {
            n: 1, rows: [{ id: 10 }], top: { id: 20 }, only: { id: 30 },
            ev: Ev::X { z: [{ id: 20 }], k: 7 },
            inner: Inner { xs: [{ id: 10 }], tag: "m" },
            list: [Inner { xs: [{ id: 20 }], tag: "p" }, Inner { xs: [], tag: "q" }],
        });
    }
    test patterns() using base {
        let Page { ev, .. } = page(2);
        match ev {
            Ev::Y(unknown, _) => assert(false),
            Ev::Y(f, k) => { let row = f else { return; }; assert_eq(row.id + k, 28); }
            _ => assert(false),
        }
        for (e, i) in events() { if let Ev::X { z, k } = e { assert_eq((len(z), k, i), (1, 1, 1)); } else { assert_eq(i, 2); } }
    }
    test generic_args() using base {
        if let Opt::Some(Wrap { v, n }) = wrapped() { assert_eq(v, [{ id: 10 }]); assert_eq(n, 1); } else { assert(false); }
    }
    test pointers_and_closures() using base {
        var p = page(1);
        let q = &p.rows;
        *q = [{ id: 99 }];
        assert_eq(p.rows, [{ id: 99 }]);
        let n_of = fn(n: int) -> page(n).n;
        assert_eq(n_of(2), 2);
    }
"#,
        5,
    );
}

#[test]
fn suite_executes_statements_and_cases_in_isolation() {
    assert_suite(
        r#"
    test writes() {
        assert_eq(add(1), 1);
        add(2);
        assert_eq(add(plus(2)), 1);
        assert_bag_eq(remove(), [{ id: 3, nm: "n" }, { nm: "n", id: 2 }]);
        assert_eq(archived(), [{ id: 1 }]);
    }
    test isolated() { seed archive { { id: 4, name: "x" } }; assert_eq(archived(), [{ id: 4 }]); }
    test cardinality_error() { assert_err(page(1)); assert_eq(len(archived()), 0); }
    test error_unwinds() {
        let z = 4;
        let div = fn(k: int) -> int { let z = 9; z / k };
        assert_err(div(0));
        assert_eq(z, 4);
    }
    test args() { assert_eq(pair((1, 2), 0, 3), 15); assert_eq(pair((1, 2), 0, unknown), 112); }
    test cases(a: int, xs: List<int>) { assert_eq(len(xs), a); } params { "none": (0, []), "two": (2, [1, plus(3)]) }
    test tuple_case(p: (int, int)) { assert_eq(p.0 + p.1, 3); } params { "x": (1, 2) }
    test block_case(a: int) { assert_eq(a, 7); } params { "x": { let y = 6; let f = fn(z: int) -> z + 1; f(y) } }
"#,
        9,
    );
}

// ---- Modules ----

#[test]
fn module_paths_resolve_to_the_same_ir() {
    let entry = r#"
import a::b as ab;
import a as aa;
import c::f as cf;
import left;
import right;
fn aliases() -> int { ab::f() * 100 + aa::f() * 10 + cf() }
fn inline() -> int { a::b::f() * 10 + c::f() }
fn inline_value() -> int { let g = c::f; g() }
fn inline_enum() -> int { let ctor = a::b::E::V; match ctor(7) { a::b::E::V(n) => n, a::b::E::W => 0 } }
fn inline_struct() -> int { let a::b::S { x } = a::b::S { x: 9 }; x }
fn diamond() -> (int, int) { (left::get(right::mk(5)), right::unwrap(left::wrap(6))) }
fn diamond_enum() -> int { match right::on() { base::St::On(n) => n, base::St::Off => 0 } }
fn local_wins() -> int { let aa = ab::S { x: 5 }; aa.x + aa::f() }
query tables() { schema::users.inner_join(schema::orders, \(u, o) -> u.id == o.user_id, \(u, o) -> { u.id, o.amount }) }
"#;
    let m = compile_multi(
        entry,
        &[
            ("a", "fn f() -> int { 1 }"),
            ("a::b", "struct S { x: int }\nenum E { V(int), W }\nfn f() -> int { 2 }"),
            ("c", "fn f() -> int { 3 }"),
            ("left", "import base;\nfn get(s: base::S) -> int { s.x }\nfn wrap(n: int) -> base::Box<int> { base::Box { v: n } }"),
            (
                "right",
                "import base::S as S2;\nimport base as bb;\nfn mk(n: int) -> S2 { S2 { x: n } }\n\
                 fn unwrap(b: bb::Box<int>) -> int { b.v }\nfn on() -> bb::St { bb::St::On(8) }",
            ),
            ("base", "struct S { x: int }\nstruct Box<T> { v: T }\nenum St { On(int), Off }"),
        ],
    )
    .unwrap();
    assert_fns(
        &m,
        &[
            ("aliases", "Int(213)"),
            ("inline", "Int(23)"),
            ("inline_value", "Int(3)"),
            ("inline_enum", "Int(7)"),
            ("inline_struct", "Int(9)"),
            ("diamond", "(Int(5), Int(6))"),
            ("diamond_enum", "Int(8)"),
            ("local_wins", "Int(6)"),
        ],
    );
    assert_queries(
        &m,
        &[(
            "tables",
            "users.InnerJoin(orders, (r0, r1) -> (r0.id == r1.user_id), {id: r0.id, amount: r1.amount}, keys=[])",
        )],
    );
}

#[test]
fn same_named_items_stay_distinct_across_modules() {
    let entry = r#"import schema::*;
import m1;
import m2 as other;
struct S { a: int }
enum E { A(int, int), B }
fn go(s: S) -> int { s.a }
fn read(e: E) -> int { match e { E::A(x, y) => x * 10 + y, E::B => 0 } }
fn structs() -> (int, int, int) { (go(S { a: 1 }), m1::go(m1::S { a: 2 }), m2::go(m2::S { b: 3 })) }
fn ctors() -> List<int> {
    let c0 = E::A;
    let c1 = m1::E::A;
    let c2 = other::E::A;
    [read(c0(1, 2)), m1::read(c1(3)), m2::read(c2((4, 5)))]
}
query q() { users.map(\u -> { u.id }) }
query event() -> m2::Ev { m2::ev() }
"#;
    let m = compile_multi(
        entry,
        &[
            (
                "m1",
                "import schema::*;\nstruct S { a: int }\nenum E { A(int) }\nfn go(s: S) -> int { s.a * 10 }\n\
                 fn read(e: E) -> int { match e { E::A(n) => n } }\nquery q() { archive.map(\\a -> { a.id }) }",
            ),
            (
                "m2",
                "import schema::*;\nstruct S { b: int }\nenum E { Z, A((int, int)) }\nenum Ev { Q { zz: rel { id: int }, aa: One<{ id: int }> } }\n\
                 fn go(s: S) -> int { s.b * 100 }\nfn read(e: E) -> int { match e { E::Z => 0, E::A((a, b)) => a * 10 + b } }\n\
                 fn ev() -> Ev { let r = archive.map(\\a -> { a.id }); Ev::Q { aa: r.one(), zz: r } }\n\
                 query q() { orders.map(\\o -> { o.amount }) }\nmodify w() { orders.filter(\\o -> o.order_id == 1).delete() }",
            ),
        ],
    )
    .unwrap();
    assert_fns(
        &m,
        &[
            ("structs", "(Int(1), Int(20), Int(300))"),
            ("ctors", "[Int(12), Int(3), Int(45)]"),
        ],
    );
    assert_queries(
        &m,
        &[
            ("q", "users.map(r0 -> {id: r0.id})"),
            ("m1::q", "archive.map(r0 -> {id: r0.id})"),
            ("other::q", "orders.map(r0 -> {amount: r0.amount})"),
        ],
    );
    assert_plans(&m, &[("other::w", "delete where r0: (r0.order_id == 1)")]);
    let event = query_text(&m, "event").0;
    assert_eq!(
        event,
        [
            "archive.map(r0 -> {id: r0.id})",
            "archive.map(r0 -> {id: r0.id}).limit(2)"
        ]
    );
}

#[test]
fn suite_calls_reach_other_modules() {
    let plan = compile_plan(
        r#"import schema::*;
import inv;
import inv::sub::deep as dq;
import inv::Page;
query top() { inv::helper() }
suite s {
    import inv::fx::base as bb;
    test entry_points() using bb {
        assert_eq(inv::q(), [{ id: 1 }]);
        assert_eq(top(), [{ id: 1 }]);
        assert_eq((dq(), inv::sub::deep()), (3, 3));
    }
    test nominal_types() using bb {
        assert_eq(inv::page(), Page { r: [{ id: 1 }] });
        assert_eq(inv::page(), inv::Page { r: [{ id: 1 }] });
    }
}
"#,
        &[
            (
                "inv",
                "import schema::*;\nstruct Page { r: rel { id: int } }\nfn helper() -> rel { id: int } { archive.map(\\a -> { a.id }) }\n\
                 query q() { helper() }\nquery page() -> Page { Page { r: helper() } }\n\
                 suite fx { db base { archive { { id: 1, name: \"a\" } } } test inner() using base { assert_eq(len(q()), 1); } }",
            ),
            ("inv::sub", "query deep() -> int { 3 }"),
        ],
    )
    .unwrap();
    let results = run_suites(&plan);
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
}

// ---- Footprint ----

#[test]
fn footprint_covers_columns_read_through_values() {
    let m = typed_module(
        r#"
struct S { q: typeof(users) }
fn older(n: int) -> (\User -> bool) { \u -> u.score > n }
fn apply(f: fn(typeof(users)) -> typeof(users), q: typeof(users)) -> typeof(users) { f(q) }
fn aged(q: typeof(users)) -> typeof(users) { q.filter(\u -> u.age == 3) }
fn narrow(p: *typeof(users)) { *p = p.filter(\u -> u.age == 3); }
fn again(q: typeof(users), n: int) -> typeof(users) { if n == 0 { q } else { again(q.filter(\u -> u.score > n), n - 1) } }
query field() { let s = S { q: users }; s.q.filter(\u -> u.active).map(\u -> { u.id }) }
query tuple() { let (a, b) = (users, orders); a.inner_join(b, \(u, o) -> u.id == o.user_id, \(u, o) -> { u.name, o.amount }) }
query higher_order() { apply(aged, users).map(\u -> { u.id }) }
query pointer() { var q = users; narrow(&q); q.map(\u -> { u.id }) }
query returned_callback() { let p = older(3); users.filter(\u -> p(u) && u.active).map(\u -> { u.id }) }
query callback_list() {
    var acc = \u: User -> false;
    for p in [\u: User -> u.score > 3, \u: User -> u.active] { let prev = acc; acc = \u -> prev(u) || p(u); }
    users.filter(acc).map(\u -> { u.id })
}
query recursive() { again(users, 2).map(\u -> { u.id }) }
query maybe_rel() {
    let m: Maybe<typeof(users)> = users.filter(\u -> u.active);
    let q = m else { return archive.map(\a -> { a.id }); };
    q.map(\u -> { u.id })
}
query dropped_sort_key() { orders.map(\o -> { o.order_id, k: o.amount }).sort(:k).map(\r -> { r.order_id }) }
"#,
    );
    // `query_text` audits each graph against `referenced_schema`.
    for q in &m.queries {
        query_text(&m, &q.name);
    }
}

#[test]
fn footprint_excludes_unread_columns_and_unreachable_helpers() {
    let m = module(
        r#"
fn dead() -> typeof(archive) { archive.filter(\a -> a.name == "z") }
query count_only() { users.aggregate(\u -> { n: count() }) }
query pruned() { orders.union_all(orders).map(\o -> { o.order_id }) }
"#,
    );
    assert_queries(
        &m,
        &[("count_only", "users.aggregate(r0 -> {n: CountAll()})")],
    );
    query_text(&m, "pruned");
    assert_eq!(footprint(&m, "users"), Vec::<String>::new());
    assert_eq!(footprint(&m, "orders"), ["order_id"]);
    assert!(!m.referenced_schema.tables.contains_key("archive"));
}

// ---- Known bugs ----

const PAGE_HELPER: &str = "fn page<R>(q: rel R, n: int) -> rel R { q.offset(0).limit(n) }\n";

#[test]
#[ignore = "BUG: relations built inside a generic `fn` keep row type `R`, so a query ending in `page(q, 5)` has no output columns (SQLite returns empty records); expected `{id: int}`"]
fn generic_helper_relation_has_concrete_row_type() {
    let m = module(&format!(
        "{PAGE_HELPER}query q() {{ page(users.map(\\u -> {{ u.id }}), 5) }}"
    ));
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_query("q", vec![])
        .unwrap();
    let root = &out.graph.nodes[out.graph.root.0 as usize];
    assert_eq!(Type::rel(root.row_type.clone()), out.return_type);
}

#[test]
#[ignore = "BUG: query slots built from a generic helper have an empty `row_type`; expected the slot's columns"]
fn generic_helper_query_slot_has_columns() {
    let m = module(&format!(
        "{PAGE_HELPER}query q() {{ (page(users.map(\\u -> {{ u.id }}), 5), 1) }}"
    ));
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_query_value("q", vec![])
        .unwrap();
    let cols: Vec<_> = out.queries[0].row_type.fields.keys().collect();
    assert_eq!(cols, ["id"]);
}

#[test]
#[ignore = "BUG: `distinct`/`union` inside a generic `fn` have row type `R`, so backends drop columns not read later (on SQLite `distinct` returns 1 row instead of 2 and `union` fails); expected {amount, user_id}"]
fn generic_dedup_nodes_keep_every_column() {
    let m = module(
        r#"
fn dedup<R>(q: rel R) -> rel R { q.distinct() }
fn merge<R>(a: rel R, b: rel R) -> rel R { a.union(b) }
query distinct() { dedup(orders.map(\o -> { o.amount, o.user_id })).map(\o -> { o.amount }) }
query union() {
    let q = orders.map(\o -> { o.amount, o.user_id });
    merge(q, q).map(\o -> { o.amount })
}
"#,
    );
    for name in ["distinct", "union"] {
        let out = Interpreter::new(&m, &MockRuntime)
            .eval_query(name, vec![])
            .unwrap();
        let node = out
            .graph
            .nodes
            .iter()
            .find(|n| {
                matches!(
                    n.kind,
                    RelNodeKind::Distinct { .. } | RelNodeKind::SetOp { .. }
                )
            })
            .unwrap();
        let Type::Record(row) = &node.row_type else {
            panic!("`{name}` node has row type `{}`", node.row_type);
        };
        let cols: Vec<_> = row.fields.keys().collect();
        assert_eq!(cols, ["amount", "user_id"], "`{name}`");
    }
}

#[test]
#[ignore = "BUG: `insert(rel)` from a generic helper has an empty column list (lowers to `INSERT INTO t ()`); expected [id, name]"]
fn insert_from_generic_helper_lists_columns() {
    let m = module(&format!(
        "{PAGE_HELPER}modify w() {{ archive.insert(page(users.map(\\u -> {{ u.id, u.name }}), 5)) }}"
    ));
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_modify("w", vec![])
        .unwrap();
    let ModPlanKind::InsertRel { columns, .. } = out.plan.kind else {
        panic!("expected insert from relation");
    };
    assert_eq!(columns, ["id", "name"]);
}

#[test]
#[ignore = "BUG: callbacks applied inside a generic callback combinator produce columns typed `()` (Postgres then binds `in` lists as JSONB[]); expected the real column types"]
fn generic_callback_combinator_keeps_column_types() {
    let m = module(
        r#"
fn negate<R>(p: \R -> bool) -> (\R -> bool) { \r -> !p(r) }
query q() { let ids = [1, 2]; users.filter(negate(\u -> u.id in ids)).map(\u -> { u.id }) }
"#,
    );
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_query("q", vec![])
        .unwrap();
    assert_eq!(audit_graphs(&m, [&out.graph]), Vec::<String>::new());
}

#[test]
#[ignore = "BUG (confirm spec): forwarding a whole pair, `\\x -> p(x)` with `p: \\(A, B) -> bool`, compiles but fails at runtime (`callback expected 2 argument(s), found 1`); expected it to equal `p`"]
fn whole_pair_parameter_can_be_forwarded_to_a_pair_callback() {
    let m = module(
        r#"
query q() {
    let p = \(u, o) -> u.id == o.user_id;
    users.inner_join(orders, \x -> p(x), \(u, o) -> { u.id, o.amount })
}
"#,
    );
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_query("q", vec![])
        .map(|o| o.graph);
    let problems = out.as_ref().map(|g| audit_graphs(&m, [g]));
    assert_eq!(problems, Ok(vec![]));
}

#[test]
#[ignore = "BUG: a record-valued `if` in a projection compiles, but the plan cannot be pruned or lowered (`expected record expression in projection`); expected a usable plan or a compile error"]
fn record_valued_if_projection_is_usable() {
    let src = r#"import schema::*;
query q() { users.map(\u -> if u.active { { id: u.id } } else { { id: 0 } }).map(\r -> { r.id }) }
"#;
    // Rejecting the program at compile time would also be a valid fix.
    if let Ok(m) = compile_multi(src, &[]) {
        let out = Interpreter::new(&m, &MockRuntime)
            .eval_query("q", vec![])
            .unwrap();
        assert_eq!(audit_graphs(&m, [&out.graph]), Vec::<String>::new());
    }
}

#[test]
#[ignore = "BUG: a record update on a callback result in `group_by` is rejected (`retains non-grouping field`) although every field is group-level (SEMANTICS 6.5 allows record updates and callbacks over group-level values); expected it to compile"]
fn group_by_projection_can_update_a_callback_result() {
    let src = r#"import schema::*;
query q() {
    let f = \(k, c) -> { k: k, c: c };
    orders.group_by(:user_id, \o -> f(o.user_id, sum(o.amount)) { n: count() }).map(\r -> { r.k, r.n })
}
"#;
    assert_eq!(compile_multi(src, &[]).map(|_| ()), Ok(()));
}

#[test]
#[ignore = "BUG: plans read every column of an `update_from_join`/`filter_join` source, but referenced_schema lists only the used ones, so dropping `orders.note` passes the schema check and breaks the statement"]
fn modification_join_sources_read_only_footprint_columns() {
    let m = module(
        r#"
modify update() { users.update_from_join(orders, \(u, o) -> u.id == o.user_id, \(u, o) -> u { score: o.amount }) }
modify delete() { users.filter_join(orders, \(u, o) -> u.id == o.user_id).delete() }
"#,
    );
    for name in ["update", "delete"] {
        let out = Interpreter::new(&m, &MockRuntime)
            .eval_modify(name, vec![])
            .unwrap();
        let source = match out.plan.kind {
            ModPlanKind::Update { from: Some(f), .. } => f.source,
            ModPlanKind::Delete {
                mut exists_filters, ..
            } => exists_filters.remove(0).source,
            other => panic!("unexpected plan {other:?}"),
        };
        assert_eq!(
            audit_graphs(&m, [&source]),
            Vec::<String>::new(),
            "`{name}`"
        );
    }
}

#[track_caller]
fn assert_footprint_covers(src: &str) {
    let m = typed_module(src);
    let out = Interpreter::new(&m, &MockRuntime)
        .eval_query("q", vec![])
        .unwrap();
    assert_eq!(audit_graphs(&m, [&out.graph]), Vec::<String>::new());
}

#[test]
#[ignore = "BUG: a callback assigned through a pointer is missing from the footprint; expected `users.score` in referenced_schema"]
fn footprint_includes_callback_assigned_through_a_pointer() {
    assert_footprint_covers(
        r#"
query q() {
    var f = \u: User -> u.id == 1;
    let p = &f;
    *p = \u -> u.score == 1;
    users.filter(f).map(\u -> { u.id })
}
"#,
    );
}

#[test]
#[ignore = "BUG: loop bodies are analyzed once, so a callback carried over two iterations is missing from the footprint; expected `users.score` in referenced_schema"]
fn footprint_includes_callback_carried_by_a_loop() {
    assert_footprint_covers(
        r#"
query q() {
    var f = \u: User -> u.id > 0;
    var g = f;
    var h = g;
    for i in [1, 2, 3] { h = g; g = f; f = \u -> u.score > 0; }
    users.filter(h).map(\u -> { u.id })
}
"#,
    );
}

#[test]
#[ignore = "BUG: columns read from a relation bound by `for` are missing from the footprint; expected `users.id` in referenced_schema"]
fn footprint_includes_relations_bound_by_for() {
    assert_footprint_covers(
        r#"
query q() {
    var out = archive.map(\a -> { a.id });
    for q in [users.filter(\u -> u.active)] { out = out.union(q.map(\u -> { u.id })); }
    out
}
"#,
    );
}

#[test]
#[ignore = "BUG: columns read from `maybe_rel ?? rel` are missing from the footprint; expected `users.id` in referenced_schema"]
fn footprint_includes_coalesced_relations() {
    assert_footprint_covers(
        r#"
query q() {
    let m: Maybe<typeof(users)> = unknown;
    (m ?? users.filter(\u -> u.active)).map(\u -> { u.id })
}
"#,
    );
}

#[test]
#[ignore = "BUG: `params` values run without escape information, so `&x` on a local `var` fails (`took address of non-escaped local`); expected the test case to pass"]
fn suite_params_can_take_the_address_of_a_local() {
    let plan = compile_plan(
        r#"suite s { test t(a: int) { assert_eq(a, 7); } params { "x": { var x = 1; let p = &x; *p = 7; x } } }"#,
        &[],
    )
    .unwrap();
    assert_eq!(run_suites(&plan), [("t [x]".to_string(), Ok(()))]);
}

#[test]
#[ignore = "BUG: a pointer-typed `test` parameter compiles, then panics (index out of bounds) because its cell belongs to another arena; expected a compile error or a working pointer"]
fn suite_pointer_params_do_not_panic() {
    let src = r#"suite s { test t(a: *int) { assert_eq(*a, 7); } params { "x": &7 } }"#;
    // Rejecting the parameter type at compile time would also be a valid fix.
    if let Ok(plan) = compile_plan(src, &[]) {
        assert_eq!(run_suites(&plan), [("t [x]".to_string(), Ok(()))]);
    }
}

/// Set in the child process of `deep_recursive_value_does_not_overflow_the_stack`.
const DEEP_VALUE_CHILD: &str = "RPCQL_IX_DEEP_VALUE_CHILD";

#[test]
#[ignore = "BUG: a recursive enum nested 9000 deep fits the default budgets but overflows the stack and aborts the process; expected a value or a RuntimeError"]
fn deep_recursive_value_does_not_overflow_the_stack() {
    if std::env::var_os(DEEP_VALUE_CHILD).is_some() {
        let m = module(
            r#"
enum L { Nil, Cons(int, L) }
fn deep() -> int {
    var l = L::Nil;
    var i = 0;
    while i < 9000 { l = L::Cons(i, l); i = i + 1; }
    i
}
"#,
        );
        let _ = eval_fn(&m, "deep");
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "deep_recursive_value_does_not_overflow_the_stack",
            "--ignored",
        ])
        .env(DEEP_VALUE_CHILD, "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "child process died: {}", out.status);
}

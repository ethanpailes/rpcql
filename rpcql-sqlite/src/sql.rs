use rpcql_core::{
    compute_needed_cols, expand_record, AggKind, BinOp, DialectError, JoinKind, Literal, ModPlan,
    ModPlanKind, OnConflictAction, OnConflictClause, ParamBinding, ParamShape, RelGraph, RelId,
    RelNode, RelNodeKind, RowId, ScalarIr, ScalarIrKind, SetOpKind, SortDir, SortKeyIr, SqlQuery,
    Type, UnOp, UnknownsOrder,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

/// Lowers a callback-free `RelGraph` into parameterized SQLite SQL (`?1, ?2, ...`).
pub fn lower(graph: &RelGraph, param_shapes: &[ParamShape]) -> Result<SqlQuery, DialectError> {
    if graph.row_lock.is_some() {
        return Err(DialectError(
            "SQLite does not support row-level locking (`lock_for_update` / `lock_for_share`); use `BEGIN IMMEDIATE` transactions instead"
                .to_string(),
        ));
    }
    let mut bindings = Vec::new();
    let mut next_alias = 0;
    let sql = lower_graph_sql(graph, param_shapes, &mut bindings, &mut next_alias)?;
    Ok(SqlQuery {
        sql,
        param_bindings: bindings,
    })
}

fn lower_graph_sql(
    graph: &RelGraph,
    param_shapes: &[ParamShape],
    bindings: &mut Vec<ParamBinding>,
    next_alias: &mut u32,
) -> Result<String, DialectError> {
    let mut ref_counts: HashMap<RelId, usize> = HashMap::new();
    let mut visited = HashSet::new();
    count_refs(graph, graph.root, &mut ref_counts, &mut visited);

    // Emit non-trivial shared nodes as CTEs in topological order.
    let mut cte_ids: Vec<RelId> = ref_counts
        .iter()
        .filter_map(|(&id, &cnt)| {
            if cnt >= 2 && !matches!(node(graph, id).kind, RelNodeKind::Scan { .. }) {
                Some(id)
            } else {
                None
            }
        })
        .collect();
    cte_ids.sort_by_key(|id| id.0);
    let cte_names: HashMap<RelId, String> = cte_ids
        .iter()
        .map(|&id| (id, format!("__cte_{}", id.0)))
        .collect();

    let mut needed_cols = compute_needed_cols(graph)?;
    let sort_plan = plan_filter_join_orders(graph, &ref_counts, &cte_names, &mut needed_cols)?;

    let mut emitter = Emitter {
        graph,
        param_shapes,
        cte_names,
        emitted_ctes: HashSet::new(),
        needed_cols,
        sort_plan,
        bindings: std::mem::take(bindings),
        next_alias: *next_alias,
        window_over: None,
    };

    let mut sql = String::new();
    if !cte_ids.is_empty() {
        sql.push_str("WITH ");
        for (i, id) in cte_ids.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            let name = emitter.cte_names[id].clone();
            let body = emitter.emit_node_inline(*id)?;
            let _ = write!(sql, "{} AS ({})", quote_ident(&name), body);
            emitter.emitted_ctes.insert(*id);
        }
        sql.push(' ');
    }

    let root_sql = emitter.emit_node_ref(graph.root, None)?;
    sql.push_str(&root_sql);
    *bindings = emitter.bindings;
    *next_alias = emitter.next_alias;
    Ok(sql)
}

fn emit_mod_exists_filters(
    exists_filters: &[rpcql_core::ModExistsFilter],
    table: &str,
    param_shapes: &[ParamShape],
    emitter: &mut Emitter<'_>,
    rows: &mut HashMap<RowId, String>,
    pred_parts: &mut Vec<String>,
) -> Result<(), DialectError> {
    for ef in exists_filters {
        let mut bindings = std::mem::take(&mut emitter.bindings);
        let sub_sql =
            lower_graph_sql(&ef.source, param_shapes, &mut bindings, &mut emitter.next_alias)?;
        emitter.bindings = bindings;
        let r_alias = row_alias(ef.right_row);
        rows.insert(ef.left_row, table.to_string());
        rows.insert(ef.right_row, r_alias.clone());
        let pred_sql = emitter.emit_scalar(&ef.pred, rows)?;
        let kw = if ef.positive { "EXISTS" } else { "NOT EXISTS" };
        pred_parts.push(format!(
            "{kw} (SELECT 1 FROM ({sub_sql}) AS {} WHERE {pred_sql})",
            quote_ident(&r_alias)
        ));
    }
    Ok(())
}

/// Lowers a `ModPlan` into parameterized SQLite SQL (`?1, ?2, ...`), returning `Ok(None)`
/// when the modification is a no-op (a dynamically composed `update` assigning zero columns,
/// an empty `InsertMany`, or `ModPlanKind::Noop`).
pub fn lower_mod(
    plan: &ModPlan,
    param_shapes: &[ParamShape],
) -> Result<Option<SqlQuery>, DialectError> {
    let empty_graph = RelGraph {
        nodes: Vec::new(),
        root: RelId(0),
        row_lock: None,
    };
    let table_sql = quote_ident(&plan.table);
    let mut emitter = Emitter {
        graph: &empty_graph,
        param_shapes,
        cte_names: HashMap::new(),
        emitted_ctes: HashSet::new(),
        needed_cols: HashMap::new(),
        sort_plan: SortCarryPlan::default(),
        bindings: Vec::new(),
        next_alias: 0,
        window_over: None,
    };

    let emit_on_conflict = |oc: &OnConflictClause,
                            emitter: &mut Emitter<'_>,
                            table: &str|
     -> Result<String, DialectError> {
        let target_sql = if oc.target.is_empty() {
            String::new()
        } else {
            let cols: Vec<String> = oc.target.iter().map(|c| quote_ident(c)).collect();
            format!(" ({})", cols.join(", "))
        };
        match &oc.action {
            OnConflictAction::DoNothing => Ok(format!(" ON CONFLICT{target_sql} DO NOTHING")),
            OnConflictAction::DoUpdate {
                existing_row,
                excluded_row,
                assignments,
            } => {
                if oc.target.is_empty() {
                    return Err(DialectError(
                        "SQLite requires at least one conflict target column for `on_conflict` update (e.g. `on_conflict(:id, \\(existing, excluded) -> ...)`)".to_string(),
                    ));
                }
                if assignments.is_empty() {
                    return Ok(format!(" ON CONFLICT{target_sql} DO NOTHING"));
                }
                let mut rows = HashMap::new();
                rows.insert(*existing_row, table.to_string());
                rows.insert(*excluded_row, "excluded".to_string());
                let mut set_parts = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    let rhs = emitter.emit_scalar(expr, &rows)?;
                    set_parts.push(format!("{} = {rhs}", quote_ident(col)));
                }
                Ok(format!(
                    " ON CONFLICT{target_sql} DO UPDATE SET {}",
                    set_parts.join(", ")
                ))
            }
        }
    };

    let mut sql = match &plan.kind {
        ModPlanKind::InsertValues {
            columns,
            values,
            on_conflict,
        } => {
            if columns.is_empty() {
                match on_conflict {
                    None => format!("INSERT INTO {table_sql} DEFAULT VALUES"),
                    Some(oc)
                        if oc.target.is_empty()
                            && matches!(oc.action, OnConflictAction::DoNothing) =>
                    {
                        format!("INSERT OR IGNORE INTO {table_sql} DEFAULT VALUES")
                    }
                    Some(oc) if oc.target.is_empty() => {
                        return Err(DialectError(
                            "SQLite requires at least one conflict target column for `on_conflict` update (e.g. `on_conflict(:id, \\(existing, excluded) -> ...)`)".to_string(),
                        ));
                    }
                    Some(_) => {
                        return Err(DialectError(
                            "SQLite does not support targeted `ON CONFLICT` clauses with `DEFAULT VALUES`; specify at least one column or use untargeted `on_conflict()`".to_string(),
                        ));
                    }
                }
            } else {
                let empty_rows = HashMap::new();
                let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                let mut vals_sql = Vec::with_capacity(values.len());
                for val in values {
                    vals_sql.push(emitter.emit_scalar(val, &empty_rows)?);
                }
                let mut s = format!(
                    "INSERT INTO {table_sql} ({}) VALUES ({})",
                    cols_sql.join(", "),
                    vals_sql.join(", ")
                );
                if let Some(oc) = on_conflict {
                    s.push_str(&emit_on_conflict(oc, &mut emitter, &plan.table)?);
                }
                s
            }
        }
        ModPlanKind::InsertMany {
            columns,
            rows,
            on_conflict,
        } => {
            if rows.is_empty() {
                return Ok(None);
            }
            let empty_rows = HashMap::new();
            let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
            let mut tuples_sql = Vec::with_capacity(rows.len());
            for row in rows {
                let mut vals_sql = Vec::with_capacity(row.len());
                for val in row {
                    vals_sql.push(emitter.emit_scalar(val, &empty_rows)?);
                }
                tuples_sql.push(format!("({})", vals_sql.join(", ")));
            }
            let mut s = format!(
                "INSERT INTO {table_sql} ({}) VALUES {}",
                cols_sql.join(", "),
                tuples_sql.join(", ")
            );
            if let Some(oc) = on_conflict {
                s.push_str(&emit_on_conflict(oc, &mut emitter, &plan.table)?);
            }
            s
        }
        ModPlanKind::InsertRel {
            columns,
            source,
            on_conflict,
        } => {
            let sub = lower(source, param_shapes)?;
            emitter.bindings = sub.param_bindings;
            let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
            let select_sql: Vec<String> = columns
                .iter()
                .map(|c| format!("_src.{}", quote_ident(c)))
                .collect();
            // Include `WHERE 1` before `ON CONFLICT` so SQLite does not parse `ON` as a join clause.
            let disambig = if on_conflict.is_some() { " WHERE 1" } else { "" };
            let mut s = format!(
                "INSERT INTO {table_sql} ({}) SELECT {} FROM ({}) AS _src{disambig}",
                cols_sql.join(", "),
                if select_sql.is_empty() {
                    "1".to_string()
                } else {
                    select_sql.join(", ")
                },
                sub.sql
            );
            if let Some(oc) = on_conflict {
                s.push_str(&emit_on_conflict(oc, &mut emitter, &plan.table)?);
            }
            s
        }
        ModPlanKind::Update {
            predicates,
            exists_filters,
            from,
            assignments,
            row,
        } => {
            if assignments.is_empty() {
                return Ok(None);
            }
            let mut rows = HashMap::new();
            rows.insert(*row, plan.table.clone());
            for (pred_row, _) in predicates {
                rows.insert(*pred_row, plan.table.clone());
            }
            let src_alias = from.as_ref().map(|f| {
                let alias = row_alias(f.source_row);
                rows.insert(f.source_row, alias.clone());
                alias
            });

            let mut set_parts = Vec::with_capacity(assignments.len());
            for (col, expr) in assignments {
                let rhs = emitter.emit_scalar(expr, &rows)?;
                set_parts.push(format!("{} = {rhs}", quote_ident(col)));
            }

            let from_clause = if let (Some(f), Some(alias)) = (from, &src_alias) {
                let mut bindings = std::mem::take(&mut emitter.bindings);
                let sub_sql = lower_graph_sql(
                    &f.source,
                    param_shapes,
                    &mut bindings,
                    &mut emitter.next_alias,
                )?;
                emitter.bindings = bindings;
                format!(" FROM ({sub_sql}) AS {}", quote_ident(alias))
            } else {
                String::new()
            };

            let mut pred_parts =
                Vec::with_capacity(predicates.len() + exists_filters.len() + usize::from(from.is_some()));
            for (_, pred) in predicates {
                let p = emitter.emit_scalar(pred, &rows)?;
                pred_parts.push(format!("({p})"));
            }
            emit_mod_exists_filters(
                exists_filters,
                &plan.table,
                param_shapes,
                &mut emitter,
                &mut rows,
                &mut pred_parts,
            )?;
            if let Some(f) = from {
                let p = emitter.emit_scalar(&f.pred, &rows)?;
                pred_parts.push(format!("({p})"));
            }
            format!(
                "UPDATE {table_sql} SET {}{from_clause} WHERE {}",
                set_parts.join(", "),
                if pred_parts.is_empty() {
                    "1".to_string()
                } else {
                    pred_parts.join(" AND ")
                }
            )
        }
        ModPlanKind::Delete {
            predicates,
            exists_filters,
        } => {
            let mut rows = HashMap::new();
            for (pred_row, _) in predicates {
                rows.insert(*pred_row, plan.table.clone());
            }
            let mut pred_parts = Vec::with_capacity(predicates.len() + exists_filters.len());
            for (_, pred) in predicates {
                let p = emitter.emit_scalar(pred, &rows)?;
                pred_parts.push(format!("({p})"));
            }
            emit_mod_exists_filters(
                exists_filters,
                &plan.table,
                param_shapes,
                &mut emitter,
                &mut rows,
                &mut pred_parts,
            )?;
            format!(
                "DELETE FROM {table_sql} WHERE {}",
                if pred_parts.is_empty() {
                    "1".to_string()
                } else {
                    pred_parts.join(" AND ")
                }
            )
        }
        ModPlanKind::Noop => return Ok(None),
    };

    if let Some(ret) = &plan.returning {
        let mut rows = HashMap::new();
        rows.insert(ret.row, plan.table.clone());
        let cols = record_columns(&ret.row_type);
        let col_set: HashSet<&str> = cols.iter().map(String::as_str).collect();
        let fields = expand_record(&ret.proj)?;
        let ret_sql = emitter.emit_select_map(&fields, &col_set, &rows)?;
        sql.push_str(" RETURNING ");
        sql.push_str(&ret_sql);
    }

    Ok(Some(SqlQuery {
        sql,
        param_bindings: emitter.bindings,
    }))
}

fn node(graph: &RelGraph, id: RelId) -> &RelNode {
    &graph.nodes[id.0 as usize]
}

fn count_refs(
    graph: &RelGraph,
    id: RelId,
    counts: &mut HashMap<RelId, usize>,
    visited: &mut HashSet<RelId>,
) {
    *counts.entry(id).or_insert(0) += 1;
    if !visited.insert(id) {
        return;
    }
    match &node(graph, id).kind {
        RelNodeKind::Scan { .. } => {}
        RelNodeKind::Filter { input, .. }
        | RelNodeKind::Map { input, .. }
        | RelNodeKind::GroupBy { input, .. }
        | RelNodeKind::Aggregate { input, .. }
        | RelNodeKind::Window { input, .. }
        | RelNodeKind::Sort { input, .. }
        | RelNodeKind::Limit { input, .. }
        | RelNodeKind::Offset { input, .. }
        | RelNodeKind::Distinct { input } => count_refs(graph, *input, counts, visited),
        RelNodeKind::Join { left, right, .. } | RelNodeKind::SetOp { left, right, .. } => {
            count_refs(graph, *left, counts, visited);
            count_refs(graph, *right, counts, visited);
        }
    }
}

#[derive(Default)]
struct SortCarryPlan {
    join_order_by: HashMap<RelId, Vec<SortKeyIr>>,
    suppressed_sorts: HashSet<RelId>,
    /// Extra hidden columns projected on `Map` or `Window` nodes (`hidden_alias -> src_col`).
    hidden_projections: HashMap<RelId, BTreeMap<String, String>>,
    /// Extra hidden columns forwarded through `Filter`, `Limit`, `Offset`, and `Filter`/`Exclude` joins.
    extra_cols: HashMap<RelId, BTreeSet<String>>,
}

struct SortTrace {
    sort_id: RelId,
    /// Nodes strictly between `sort_id` and the target join, ordered bottom-up (`sort_id`'s parent first).
    path: Vec<RelId>,
    /// True when no `Limit`, `Offset`, `Distinct`, `Window`, or CTE boundary sits at `sort_id` or in `path`.
    flat: bool,
}

fn trace_sort_origin(
    graph: &RelGraph,
    start: RelId,
    cte_names: &HashMap<RelId, String>,
) -> Option<SortTrace> {
    let mut path = Vec::new();
    let mut flat = true;
    let mut cur = start;
    loop {
        if cte_names.contains_key(&cur) {
            flat = false;
        }
        match &node(graph, cur).kind {
            RelNodeKind::Sort { keys, .. } => {
                if keys.is_empty() {
                    return None;
                }
                path.reverse();
                return Some(SortTrace {
                    sort_id: cur,
                    path,
                    flat,
                });
            }
            RelNodeKind::Filter { input, .. } | RelNodeKind::Map { input, .. } => {
                path.push(cur);
                cur = *input;
            }
            RelNodeKind::Join { kind, left, .. }
                if matches!(kind, JoinKind::Filter | JoinKind::Exclude) =>
            {
                path.push(cur);
                cur = *left;
            }
            RelNodeKind::Limit { input, .. }
            | RelNodeKind::Offset { input, .. }
            | RelNodeKind::Distinct { input }
            | RelNodeKind::Window { input, .. } => {
                flat = false;
                path.push(cur);
                cur = *input;
            }
            RelNodeKind::Scan { .. }
            | RelNodeKind::Join { .. }
            | RelNodeKind::GroupBy { .. }
            | RelNodeKind::Aggregate { .. }
            | RelNodeKind::SetOp { .. } => return None,
        }
    }
}

fn get_expanded_proj<'a>(
    cache: &'a mut HashMap<RelId, BTreeMap<String, ScalarIr>>,
    id: RelId,
    proj: &ScalarIr,
) -> Result<&'a BTreeMap<String, ScalarIr>, DialectError> {
    if !cache.contains_key(&id) {
        cache.insert(id, expand_record(proj)?);
    }
    Ok(&cache[&id])
}

fn find_passthrough_col(
    fields: &BTreeMap<String, ScalarIr>,
    row: RowId,
    src_col: &str,
) -> Option<String> {
    let matches_src = |expr: &ScalarIr| {
        matches!(&expr.kind, ScalarIrKind::Col { row: r, field } if *r == row && field == src_col)
    };
    if let Some(expr) = fields.get(src_col)
        && matches_src(expr)
    {
        return Some(src_col.to_string());
    }
    fields
        .iter()
        .find(|(_, expr)| matches_src(expr))
        .map(|(name, _)| name.clone())
}

struct HiddenAliasAlloc<'a> {
    graph: &'a RelGraph,
    hidden_by_src: HashMap<(RelId, String), String>,
    used_names: Option<HashSet<String>>,
    next_hidden: u32,
}

impl<'a> HiddenAliasAlloc<'a> {
    fn new(graph: &'a RelGraph) -> Self {
        Self {
            graph,
            hidden_by_src: HashMap::new(),
            used_names: None,
            next_hidden: 0,
        }
    }

    fn get_or_alloc(
        &mut self,
        node_id: RelId,
        src_col: &str,
        is_hidden: bool,
        plan: &mut SortCarryPlan,
    ) -> String {
        let key = (node_id, src_col.to_string());
        if let Some(existing) = self.hidden_by_src.get(&key) {
            return existing.clone();
        }
        let alias = if is_hidden {
            src_col.to_string()
        } else {
            let names = self.used_names.get_or_insert_with(|| {
                let mut set = HashSet::new();
                set.insert("__empty".to_string());
                for n in &self.graph.nodes {
                    if let Type::Record(r) = &n.row_type {
                        set.extend(r.fields.keys().cloned());
                    }
                }
                set
            });
            loop {
                let cand = format!("__rpcql_sort_{}", self.next_hidden);
                self.next_hidden += 1;
                if names.insert(cand.clone()) {
                    break cand;
                }
            }
        };
        self.hidden_by_src.insert(key, alias.clone());
        plan.hidden_projections
            .entry(node_id)
            .or_default()
            .insert(alias.clone(), src_col.to_string());
        alias
    }
}

/// Computes `ORDER BY` preservation metadata for `filter_join` and `exclude_join` nodes.
///
/// When the path from the nearest upstream `Sort` is flat (no `Limit`, `Offset`, `Distinct`,
/// `Window`, or CTE boundary), the upstream `Sort` and any intermediate `filter_join`/`exclude_join`
/// `ORDER BY` clauses are suppressed so only the outermost semi/anti join emits a single flat
/// `ORDER BY`. When a `Map` or `Window` drops or overwrites a sort key, a collision-free hidden
/// column carries the original key forward without leaking it into the join's output `SELECT`.
fn plan_filter_join_orders(
    graph: &RelGraph,
    ref_counts: &HashMap<RelId, usize>,
    cte_names: &HashMap<RelId, String>,
    needed_cols: &mut HashMap<RelId, BTreeSet<String>>,
) -> Result<SortCarryPlan, DialectError> {
    let mut plan = SortCarryPlan::default();
    let mut suppressed_joins: HashSet<RelId> = HashSet::new();
    let mut expanded_projs: HashMap<RelId, BTreeMap<String, ScalarIr>> = HashMap::new();
    let mut hidden_alloc = HiddenAliasAlloc::new(graph);

    for raw_id in (0..graph.nodes.len()).rev() {
        let join_id = RelId(raw_id as u32);
        if !ref_counts.contains_key(&join_id) || suppressed_joins.contains(&join_id) {
            continue;
        }
        let RelNodeKind::Join {
            kind: JoinKind::Filter | JoinKind::Exclude,
            left,
            ..
        } = &node(graph, join_id).kind
        else {
            continue;
        };
        let Some(trace) = trace_sort_origin(graph, *left, cte_names) else {
            continue;
        };
        let RelNodeKind::Sort { keys, .. } = &node(graph, trace.sort_id).kind else {
            unreachable!();
        };

        let mut resolved_keys = Vec::with_capacity(keys.len());
        for sk in keys {
            // Check whether `sk` survives `Distinct` before mutating `plan` or `needed_cols`.
            let mut cur_real = Some(sk.field.clone());
            let mut dropped_at_distinct = false;
            for &nid in &trace.path {
                match &node(graph, nid).kind {
                    RelNodeKind::Map { row, proj, .. } | RelNodeKind::Window { row, proj, .. } => {
                        if let Some(src) = &cur_real {
                            let fields = get_expanded_proj(&mut expanded_projs, nid, proj)?;
                            cur_real = find_passthrough_col(fields, *row, src);
                        }
                    }
                    RelNodeKind::Distinct { .. } => {
                        if cur_real.is_none() {
                            // Injecting a hidden column into `SELECT DISTINCT` would change
                            // deduplication, and keeping only later keys would break lexicographic
                            // order. Because SQLite lacks `DISTINCT ON`, stop at the first lost key
                            // (matching `rpcql-mysql` and existing `sort().map().distinct()` lowering).
                            dropped_at_distinct = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if dropped_at_distinct {
                break;
            }

            if !trace.flat {
                needed_cols
                    .entry(trace.sort_id)
                    .or_default()
                    .insert(sk.field.clone());
            }
            let mut cur_name = sk.field.clone();
            let mut is_hidden = false;
            for &nid in &trace.path {
                match &node(graph, nid).kind {
                    RelNodeKind::Filter { .. }
                    | RelNodeKind::Limit { .. }
                    | RelNodeKind::Offset { .. }
                    | RelNodeKind::Join {
                        kind: JoinKind::Filter | JoinKind::Exclude,
                        ..
                    } => {
                        if is_hidden {
                            plan.extra_cols
                                .entry(nid)
                                .or_default()
                                .insert(cur_name.clone());
                        } else {
                            needed_cols.entry(nid).or_default().insert(cur_name.clone());
                        }
                    }
                    RelNodeKind::Distinct { .. } => {
                        needed_cols.entry(nid).or_default().insert(cur_name.clone());
                    }
                    RelNodeKind::Map { row, proj, .. } | RelNodeKind::Window { row, proj, .. } => {
                        if !is_hidden {
                            let fields = get_expanded_proj(&mut expanded_projs, nid, proj)?;
                            if let Some(out_col) = find_passthrough_col(fields, *row, &cur_name) {
                                needed_cols.entry(nid).or_default().insert(out_col.clone());
                                cur_name = out_col;
                                continue;
                            }
                        }
                        cur_name = hidden_alloc.get_or_alloc(nid, &cur_name, is_hidden, &mut plan);
                        is_hidden = true;
                    }
                    _ => unreachable!(),
                }
            }
            resolved_keys.push(SortKeyIr {
                field: cur_name,
                dir: sk.dir,
                unknowns: sk.unknowns,
            });
        }

        if resolved_keys.is_empty() {
            continue;
        }
        if trace.flat {
            plan.suppressed_sorts.insert(trace.sort_id);
            for &nid in &trace.path {
                if matches!(
                    node(graph, nid).kind,
                    RelNodeKind::Join {
                        kind: JoinKind::Filter | JoinKind::Exclude,
                        ..
                    }
                ) {
                    suppressed_joins.insert(nid);
                }
            }
        }
        plan.join_order_by.insert(join_id, resolved_keys);
    }

    Ok(plan)
}

struct Emitter<'a> {
    graph: &'a RelGraph,
    param_shapes: &'a [ParamShape],
    cte_names: HashMap<RelId, String>,
    emitted_ctes: HashSet<RelId>,
    needed_cols: HashMap<RelId, BTreeSet<String>>,
    sort_plan: SortCarryPlan,
    bindings: Vec<ParamBinding>,
    next_alias: u32,
    window_over: Option<String>,
}

impl<'a> Emitter<'a> {
    fn fresh_alias(&mut self) -> String {
        let id = self.next_alias;
        self.next_alias += 1;
        format!("_p{id}")
    }

    fn node_cols(&self, id: RelId) -> Vec<String> {
        self.needed_cols
            .get(&id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn node_out_cols(&self, mut id: RelId) -> Vec<String> {
        while self.sort_plan.suppressed_sorts.contains(&id) {
            if let RelNodeKind::Sort { input, .. } = &node(self.graph, id).kind {
                id = *input;
            } else {
                break;
            }
        }
        let mut cols = self.node_cols(id);
        if let Some(hidden) = self.sort_plan.hidden_projections.get(&id) {
            cols.extend(hidden.keys().cloned());
        }
        if let Some(extra) = self.sort_plan.extra_cols.get(&id) {
            cols.extend(extra.iter().cloned());
        }
        cols
    }

    fn emit_node_ref(
        &mut self,
        id: RelId,
        only_cols: Option<&[String]>,
    ) -> Result<String, DialectError> {
        if self.emitted_ctes.contains(&id) {
            let name = &self.cte_names[&id];
            let select = match only_cols {
                Some(cols) => select_cols_plain(cols),
                None => select_cols_plain(&self.node_out_cols(id)),
            };
            return Ok(format!("SELECT {select} FROM {}", quote_ident(name)));
        }
        let inner = self.emit_node_inline(id)?;
        if let Some(cols) = only_cols {
            let full = self.node_out_cols(id);
            if cols != full.as_slice() {
                let alias = self.fresh_alias();
                return Ok(format!(
                    "SELECT {} FROM ({inner}) AS {}",
                    select_cols_qualified(&alias, cols),
                    quote_ident(&alias)
                ));
            }
        }
        Ok(inner)
    }

    fn emit_node_inline(&mut self, id: RelId) -> Result<String, DialectError> {
        let n = node(self.graph, id);
        let cols = self.node_cols(id);
        let col_set: HashSet<&str> = cols.iter().map(String::as_str).collect();
        match &n.kind {
            RelNodeKind::Scan { table } => {
                let select = select_cols_plain(&cols);
                Ok(format!("SELECT {select} FROM {}", quote_ident(table)))
            }
            RelNodeKind::Filter { input, row, pred } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let where_sql = self.emit_scalar(pred, &rows)?;
                let out_cols = self.node_out_cols(id);
                let select = select_cols_qualified(&alias, &out_cols);
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {} WHERE {where_sql}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Map { input, row, proj } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let select =
                    self.emit_select_map_with_hidden(id, &alias, &fields, &col_set, &rows)?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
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
            } => {
                let l_alias = row_alias(*left_row);
                let r_alias = row_alias(*right_row);
                let l_sub = self.emit_node_ref(*left, None)?;
                let r_sub = self.emit_node_ref(*right, None)?;
                let mut rows = HashMap::new();
                rows.insert(*left_row, l_alias.clone());
                rows.insert(*right_row, r_alias.clone());

                if matches!(kind, JoinKind::Filter | JoinKind::Exclude) {
                    let out_cols = self.node_out_cols(id);
                    let select = select_cols_qualified(&l_alias, &out_cols);
                    let kw = if matches!(kind, JoinKind::Filter) {
                        "EXISTS"
                    } else {
                        "NOT EXISTS"
                    };
                    let pred_expr = pred.as_ref().ok_or_else(|| {
                        DialectError("filter_join/exclude_join missing predicate".to_string())
                    })?;
                    let on_sql = self.emit_scalar(pred_expr, &rows)?;
                    let mut out = format!(
                        "SELECT {select} FROM ({l_sub}) AS {} WHERE {kw} (SELECT 1 FROM ({r_sub}) AS {} WHERE {on_sql})",
                        quote_ident(&l_alias),
                        quote_ident(&r_alias)
                    );
                    if let Some(keys) = self.sort_plan.join_order_by.get(&id) {
                        let _ = write!(out, " ORDER BY {}", format_order_by(&l_alias, keys));
                    }
                    return Ok(out);
                }

                let select = if let Some(p) = proj {
                    let fields = expand_record(p)?;
                    self.emit_select_map(&fields, &col_set, &rows)?
                } else if cols.is_empty() {
                    "1 AS \"__empty\"".to_string()
                } else {
                    let merged_set: HashSet<&str> =
                        merged_keys.iter().map(|(k, _)| k.as_str()).collect();
                    let l_cols: HashSet<String> =
                        record_columns(&node(self.graph, *left).row_type)
                            .into_iter()
                            .collect();
                    let parts: Vec<String> = cols
                        .iter()
                        .map(|c| {
                            if merged_set.contains(c.as_str()) {
                                format!(
                                    "COALESCE({}.{}, {}.{}) AS {}",
                                    quote_ident(&l_alias),
                                    quote_ident(c),
                                    quote_ident(&r_alias),
                                    quote_ident(c),
                                    quote_ident(c)
                                )
                            } else if l_cols.contains(c) {
                                format!(
                                    "{}.{} AS {}",
                                    quote_ident(&l_alias),
                                    quote_ident(c),
                                    quote_ident(c)
                                )
                            } else {
                                format!(
                                    "{}.{} AS {}",
                                    quote_ident(&r_alias),
                                    quote_ident(c),
                                    quote_ident(c)
                                )
                            }
                        })
                        .collect();
                    parts.join(", ")
                };

                let join_kw = match kind {
                    JoinKind::Inner => "INNER JOIN",
                    JoinKind::Left => "LEFT JOIN",
                    JoinKind::Right => "RIGHT JOIN",
                    JoinKind::Outer => "FULL OUTER JOIN",
                    JoinKind::Cross => "CROSS JOIN",
                    JoinKind::Filter | JoinKind::Exclude => unreachable!(),
                };

                let mut out = format!(
                    "SELECT {select} FROM ({l_sub}) AS {} {join_kw} ({r_sub}) AS {}",
                    quote_ident(&l_alias),
                    quote_ident(&r_alias)
                );
                if let Some(p) = pred {
                    let on_sql = self.emit_scalar(p, &rows)?;
                    let _ = write!(out, " ON {on_sql}");
                }
                Ok(out)
            }
            RelNodeKind::GroupBy {
                input,
                row,
                keys,
                proj,
            } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let select = self.emit_select_map(&fields, &col_set, &rows)?;
                let group_by: Vec<String> = keys
                    .iter()
                    .map(|k| format!("{}.{}", quote_ident(&alias), quote_ident(k)))
                    .collect();
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {} GROUP BY {}",
                    quote_ident(&alias),
                    group_by.join(", ")
                ))
            }
            RelNodeKind::Aggregate { input, row, proj } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let select = self.emit_select_map(&fields, &col_set, &rows)?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Window {
                input,
                row,
                partition_by,
                order_by,
                frame,
                proj,
            } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut parts = Vec::new();
                if !partition_by.is_empty() {
                    let pb: Vec<String> = partition_by
                        .iter()
                        .map(|k| format!("{}.{}", quote_ident(&alias), quote_ident(k)))
                        .collect();
                    parts.push(format!("PARTITION BY {}", pb.join(", ")));
                }
                if !order_by.is_empty() {
                    parts.push(format!("ORDER BY {}", format_order_by(&alias, order_by)));
                }
                if let Some(f) = frame {
                    parts.push(f.to_sql());
                }
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let prev_over = self.window_over.replace(parts.join(" "));
                let select_res =
                    self.emit_select_map_with_hidden(id, &alias, &fields, &col_set, &rows);
                self.window_over = prev_over;
                let select = select_res?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Sort { input, keys } => {
                if self.sort_plan.suppressed_sorts.contains(&id) {
                    return self.emit_node_ref(*input, None);
                }
                let alias = format!("_s{}", id.0);
                let sub = self.emit_node_ref(*input, None)?;
                let select = select_cols_qualified(&alias, &cols);
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {} ORDER BY {}",
                    quote_ident(&alias),
                    format_order_by(&alias, keys)
                ))
            }
            RelNodeKind::Limit { input, count } => {
                let alias = format!("_s{}", id.0);
                let out_cols = self.node_out_cols(id);
                let sub = self.emit_node_ref(*input, Some(&out_cols))?;
                Ok(format!(
                    "SELECT * FROM ({sub}) AS {} LIMIT {count}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Offset { input, count } => {
                let alias = format!("_s{}", id.0);
                let out_cols = self.node_out_cols(id);
                let sub = self.emit_node_ref(*input, Some(&out_cols))?;
                // SQLite requires `LIMIT -1` when specifying `OFFSET` without `LIMIT`.
                Ok(format!(
                    "SELECT * FROM ({sub}) AS {} LIMIT -1 OFFSET {count}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Distinct { input } => {
                let alias = format!("_s{}", id.0);
                let all_cols = record_columns(&n.row_type);
                let sub = self.emit_node_ref(*input, Some(&all_cols))?;
                let inner_select = select_cols_qualified(&alias, &all_cols);
                let distinct_sql = format!(
                    "SELECT DISTINCT {inner_select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                );
                if cols == all_cols {
                    Ok(distinct_sql)
                } else {
                    let outer_alias = self.fresh_alias();
                    let outer_select = select_cols_qualified(&outer_alias, &cols);
                    Ok(format!(
                        "SELECT {outer_select} FROM ({distinct_sql}) AS {}",
                        quote_ident(&outer_alias)
                    ))
                }
            }
            RelNodeKind::SetOp { kind, left, right } => {
                let all_cols = record_columns(&n.row_type);
                let req = if matches!(kind, SetOpKind::UnionAll) {
                    cols.as_slice()
                } else {
                    all_cols.as_slice()
                };
                let l_sub = self.emit_node_ref(*left, Some(req))?;
                let r_sub = self.emit_node_ref(*right, Some(req))?;
                let op = match kind {
                    SetOpKind::Union => "UNION",
                    SetOpKind::UnionAll => "UNION ALL",
                    SetOpKind::Intersect => "INTERSECT",
                    SetOpKind::Except => "EXCEPT",
                };
                // Wrap both sides in `SELECT * FROM (...)` because SQLite forbids parenthesized compound selects.
                Ok(format!(
                    "SELECT * FROM ({l_sub}) {op} SELECT * FROM ({r_sub})"
                ))
            }
        }
    }

    fn emit_select_map(
        &mut self,
        fields: &BTreeMap<String, ScalarIr>,
        keep: &HashSet<&str>,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        let mut parts = Vec::with_capacity(fields.len());
        for (name, expr) in fields {
            if !keep.contains(name.as_str()) {
                continue;
            }
            let e = self.emit_scalar(expr, rows)?;
            parts.push(format!("{e} AS {}", quote_ident(name)));
        }
        if parts.is_empty() {
            return Ok("1 AS \"__empty\"".to_string());
        }
        Ok(parts.join(", "))
    }

    fn emit_select_map_with_hidden(
        &mut self,
        id: RelId,
        alias: &str,
        fields: &BTreeMap<String, ScalarIr>,
        keep: &HashSet<&str>,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        let mut parts = Vec::with_capacity(fields.len());
        for (name, expr) in fields {
            if !keep.contains(name.as_str()) {
                continue;
            }
            let e = self.emit_scalar(expr, rows)?;
            parts.push(format!("{e} AS {}", quote_ident(name)));
        }
        if let Some(hidden) = self.sort_plan.hidden_projections.get(&id) {
            for (hidden_alias, src_col) in hidden {
                parts.push(format!(
                    "{}.{} AS {}",
                    quote_ident(alias),
                    quote_ident(src_col),
                    quote_ident(hidden_alias)
                ));
            }
        }
        if parts.is_empty() {
            return Ok("1 AS \"__empty\"".to_string());
        }
        Ok(parts.join(", "))
    }

    fn push_param(&mut self, binding: ParamBinding) -> String {
        self.bindings.push(binding);
        format!("?{}", self.bindings.len())
    }

    fn emit_scalar(
        &mut self,
        s: &ScalarIr,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        match &s.kind {
            ScalarIrKind::Literal(lit) => match lit {
                Literal::Int(i) => Ok(i.to_string()),
                Literal::Float(f) => {
                    if f.is_nan() {
                        Err(DialectError(
                            "SQLite does not support NaN float literals".to_string(),
                        ))
                    } else if *f == f64::INFINITY {
                        Ok("9e999".to_string())
                    } else if *f == f64::NEG_INFINITY {
                        Ok("(-9e999)".to_string())
                    } else {
                        Ok(format!("{f:?}"))
                    }
                }
                Literal::String(st) => Ok(format!("'{}'", st.replace('\'', "''"))),
                Literal::Bool(true) => Ok("1".to_string()),
                Literal::Bool(false) => Ok("0".to_string()),
                Literal::Unknown | Literal::Unit => Ok("NULL".to_string()),
            },
            ScalarIrKind::Col { row, field } => {
                let alias = rows.get(row).ok_or_else(|| {
                    DialectError(format!("unbound row {row:?} during SQL lowering"))
                })?;
                Ok(format!("{}.{}", quote_ident(alias), quote_ident(field)))
            }
            ScalarIrKind::Param(idx) => Ok(self.push_param(ParamBinding::Whole(*idx))),
            ScalarIrKind::Unary { op, expr } => {
                let inner = self.emit_scalar(expr, rows)?;
                Ok(match op {
                    UnOp::Neg => format!("(-({inner}))"),
                    UnOp::Not => format!("(NOT ({inner}))"),
                })
            }
            ScalarIrKind::Binary { op, left, right } => {
                let l = self.emit_scalar(left, rows)?;
                let r = self.emit_scalar(right, rows)?;
                Ok(match op {
                    BinOp::Coalesce => format!("COALESCE({l}, {r})"),
                    BinOp::Add => format!("({l} + {r})"),
                    BinOp::Sub => format!("({l} - {r})"),
                    BinOp::Mul => format!("({l} * {r})"),
                    BinOp::Div => format!("({l} / {r})"),
                    BinOp::Mod => {
                        if matches!(s.ty.unwrap_maybe(), Type::Scalar(st) if st.as_str() == "real")
                            || matches!(left.ty.unwrap_maybe(), Type::Scalar(st) if st.as_str() == "real")
                        {
                            format!("(({l}) - CAST((({l}) / ({r})) AS INTEGER) * ({r}))")
                        } else {
                            format!("({l} % {r})")
                        }
                    }
                    BinOp::Eq => format!("({l} = {r})"),
                    BinOp::Ne => format!("({l} <> {r})"),
                    BinOp::Lt => format!("({l} < {r})"),
                    BinOp::Le => format!("({l} <= {r})"),
                    BinOp::Gt => format!("({l} > {r})"),
                    BinOp::Ge => format!("({l} >= {r})"),
                    BinOp::And => format!("({l} AND {r})"),
                    BinOp::Or => format!("({l} OR {r})"),
                    BinOp::In => {
                        return Err(DialectError(
                            "unexpected `BinOp::In` in ScalarIr (expected InList/InParam)"
                                .to_string(),
                        ));
                    }
                })
            }
            ScalarIrKind::InList { expr, items } => {
                if items.is_empty() {
                    return Ok("0".to_string());
                }
                let e = self.emit_scalar(expr, rows)?;
                let parts = items
                    .iter()
                    .map(|it| self.emit_scalar(it, rows))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!("(({e}) IN ({}))", parts.join(", ")))
            }
            ScalarIrKind::InParam { expr, param } => {
                let shape = self.param_shapes.get(*param).copied().ok_or_else(|| {
                    DialectError(format!("missing param shape for index {param}"))
                })?;
                let ParamShape::List(len) = shape else {
                    return Err(DialectError(format!(
                        "expected list param shape for `in` at index {param}"
                    )));
                };
                if len == 0 {
                    return Ok("0".to_string());
                }
                let e = self.emit_scalar(expr, rows)?;
                let placeholders: Vec<String> = (0..len)
                    .map(|i| {
                        self.push_param(ParamBinding::ListElem {
                            param: *param,
                            index: i,
                        })
                    })
                    .collect();
                Ok(format!("(({e}) IN ({}))", placeholders.join(", ")))
            }
            ScalarIrKind::IsUnknown(expr) => {
                let e = self.emit_scalar(expr, rows)?;
                Ok(format!("(({e}) IS NULL)"))
            }
            ScalarIrKind::Cast { expr, target } => {
                let e = self.emit_scalar(expr, rows)?;
                match target.as_str() {
                    "bool" => {
                        let from = match expr.ty.unwrap_maybe() {
                            Type::Scalar(st) => st.as_str(),
                            _ => "",
                        };
                        match from {
                            "text" => Ok(format!(
                                "(CASE trim(({e}), ' ' || char(9, 10, 11, 12, 13)) WHEN 'true' THEN 1 WHEN '1' THEN 1 WHEN 'false' THEN 0 WHEN '0' THEN 0 ELSE NULL END)"
                            )),
                            "blob" => Ok(format!(
                                "(CASE trim(CAST(({e}) AS TEXT), ' ' || char(9, 10, 11, 12, 13)) WHEN 'true' THEN 1 WHEN '1' THEN 1 WHEN 'false' THEN 0 WHEN '0' THEN 0 ELSE NULL END)"
                            )),
                            "real" => Ok(format!("(CAST(({e}) AS REAL) <> 0.0)")),
                            _ => Ok(format!("(CAST(({e}) AS INTEGER) <> 0)")),
                        }
                    }
                    "int" => Ok(format!("CAST(({e}) AS INTEGER)")),
                    "real" => Ok(format!("CAST(({e}) AS REAL)")),
                    "text" => Ok(format!("CAST(({e}) AS TEXT)")),
                    "blob" => Ok(format!("CAST(({e}) AS BLOB)")),
                    other => Err(DialectError(format!(
                        "cannot lower SQLite CAST to `{other}`"
                    ))),
                }
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let c = self.emit_scalar(cond, rows)?;
                let t = self.emit_scalar(then_expr, rows)?;
                let e = self.emit_scalar(else_expr, rows)?;
                Ok(format!("(CASE WHEN ({c}) THEN ({t}) ELSE ({e}) END)"))
            }
            ScalarIrKind::HostCall { name, args } => {
                let parts = args
                    .iter()
                    .map(|a| self.emit_scalar(a, rows))
                    .collect::<Result<Vec<_>, _>>()?;
                if name == "like" && parts.len() == 2 {
                    Ok(format!("(({}) LIKE ({}))", parts[0], parts[1]))
                } else if name == "glob" && parts.len() == 2 {
                    Ok(format!("(({}) GLOB ({}))", parts[0], parts[1]))
                } else {
                    Ok(format!("{name}({})", parts.join(", ")))
                }
            }
            ScalarIrKind::Agg { kind, arg } => {
                let call = match kind {
                    AggKind::CountAll => "COUNT(*)".to_string(),
                    AggKind::Count => {
                        format!("COUNT({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                    }
                    AggKind::CountDistinct => format!(
                        "COUNT(DISTINCT {})",
                        self.emit_scalar(arg.as_ref().unwrap(), rows)?
                    ),
                    AggKind::Sum => {
                        format!("SUM({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                    }
                    AggKind::Avg => {
                        format!("AVG({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                    }
                    AggKind::Min => {
                        format!("MIN({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                    }
                    AggKind::Max => {
                        format!("MAX({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                    }
                    AggKind::Custom(name) => {
                        if let Some(a) = arg {
                            format!("{name}({})", self.emit_scalar(a, rows)?)
                        } else {
                            format!("{name}()")
                        }
                    }
                };
                if let Some(over) = &self.window_over {
                    Ok(format!("{call} OVER ({over})"))
                } else {
                    Ok(call)
                }
            }
            ScalarIrKind::WindowCall { kind, args } => {
                let Some(over) = self.window_over.clone() else {
                    return Err(DialectError(format!(
                        "window function `{}` outside window context",
                        kind.sql_name()
                    )));
                };
                let prev = self.window_over.take();
                let parts_res = args
                    .iter()
                    .map(|a| self.emit_scalar(a, rows))
                    .collect::<Result<Vec<_>, _>>();
                self.window_over = prev;
                let parts = parts_res?;
                Ok(format!("{}({}) OVER ({over})", kind.sql_name(), parts.join(", ")))
            }
            other => Err(DialectError(format!(
                "unsupported ScalarIr node in scalar SQL context: {other:?}"
            ))),
        }
    }
}

fn format_order_by(alias: &str, keys: &[SortKeyIr]) -> String {
    keys.iter()
        .map(|k| {
            let dir = match k.dir {
                SortDir::Asc => "ASC",
                SortDir::Desc => "DESC",
            };
            let nulls = match k.unknowns {
                UnknownsOrder::First => "NULLS FIRST",
                UnknownsOrder::Last => "NULLS LAST",
            };
            format!("{}.{} {dir} {nulls}", quote_ident(alias), quote_ident(&k.field))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn record_columns(ty: &Type) -> Vec<String> {
    match ty {
        Type::Record(r) => r.fields.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn select_cols_plain(cols: &[String]) -> String {
    if cols.is_empty() {
        "1 AS \"__empty\"".to_string()
    } else {
        cols.iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn select_cols_qualified(alias: &str, cols: &[String]) -> String {
    if cols.is_empty() {
        "1 AS \"__empty\"".to_string()
    } else {
        cols.iter()
            .map(|c| {
                format!(
                    "{}.{} AS {}",
                    quote_ident(alias),
                    quote_ident(c),
                    quote_ident(c)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn row_alias(row: RowId) -> String {
    format!("_r{}", row.0)
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

use crate::codegen::pg_sql_type;
use rpcql_core::{
    compute_needed_cols, expand_record, AggKind, BinOp, Catalog, DialectError, JoinKind, Literal,
    ModPlan, ModPlanKind, OnConflictAction, OnConflictClause, ParamBinding, ParamShape, RelGraph,
    RelId, RelNode, RelNodeKind, RowId, ScalarIr, ScalarIrKind, SetOpKind, SortDir, SortKeyIr,
    SqlQuery, Type, UnOp, UnknownsOrder,
};
use std::collections::{hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

/// Lowers a callback-free `RelGraph` into parameterized PostgreSQL SQL (`$1, $2, ...`).
///
/// Non-empty `in` list captures emit `((expr) = ANY($k))` with `ParamBinding::Whole(param)`;
/// empty lists emit `FALSE` (matching SQL `IN` semantics without needing an array cast).
pub fn lower(graph: &RelGraph, param_shapes: &[ParamShape]) -> Result<SqlQuery, DialectError> {
    let mut bindings = Vec::new();
    let mut next_alias = 0;
    let mut sql = lower_graph_sql(graph, param_shapes, &mut bindings, &mut next_alias)?;
    if let Some(lock) = graph.row_lock {
        match lock.mode {
            rpcql_core::RowLockMode::Update => sql.push_str(" FOR UPDATE"),
            rpcql_core::RowLockMode::Share => sql.push_str(" FOR SHARE"),
        }
        match lock.wait {
            rpcql_core::RowLockWait::Wait => {}
            rpcql_core::RowLockWait::NoWait => sql.push_str(" NOWAIT"),
            rpcql_core::RowLockWait::SkipLocked => sql.push_str(" SKIP LOCKED"),
        }
    }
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

    let needed_cols = compute_needed_cols(graph)?;
    let order_plan = plan_filter_join_ordering(graph, &ref_counts, &cte_names)?;

    let mut emitter = Emitter {
        graph,
        param_shapes,
        cte_names,
        emitted_ctes: HashSet::new(),
        needed_cols,
        order_plan,
        bindings: std::mem::take(bindings),
        next_alias: *next_alias,
        window_over: None,
        cast_text_rows: HashSet::new(),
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
        emitter.cast_text_rows.insert(ef.left_row);
        let pred_sql = emitter.emit_scalar(&ef.pred, rows)?;
        let kw = if ef.positive { "EXISTS" } else { "NOT EXISTS" };
        pred_parts.push(format!(
            "{kw} (SELECT 1 FROM ({sub_sql}) AS {} WHERE {pred_sql})",
            quote_ident(&r_alias)
        ));
    }
    Ok(())
}

/// Lowers a `ModPlan` into parameterized PostgreSQL SQL without catalog custom-type metadata,
/// returning `Ok(None)` for `ModPlanKind::Noop`, an empty `InsertMany`, or a dynamically composed
/// `update` that assigns zero columns.
pub fn lower_mod(
    plan: &ModPlan,
    param_shapes: &[ParamShape],
) -> Result<Option<SqlQuery>, DialectError> {
    lower_mod_with_catalog(plan, param_shapes, None)
}

/// Lowers a `ModPlan` into parameterized PostgreSQL SQL (`$1, $2, ...`), returning `Ok(None)`
/// for `ModPlanKind::Noop`, an empty `InsertMany`, or a dynamically composed `update` that
/// assigns zero columns.
///
/// When `catalog` is provided, columns backed by PostgreSQL custom ENUM types receive explicit
/// `CAST(... AS "enum_type")` wrappers on assignment so `TEXTOID` SPI parameters work uniformly.
pub fn lower_mod_with_catalog(
    plan: &ModPlan,
    param_shapes: &[ParamShape],
    catalog: Option<&Catalog>,
) -> Result<Option<SqlQuery>, DialectError> {
    let empty_graph = RelGraph {
        nodes: Vec::new(),
        root: RelId(0),
        row_lock: None,
    };
    let custom_types = catalog
        .and_then(|c| c.get(&plan.table))
        .map(|t| &t.custom_types);
    let table_sql = quote_ident(&plan.table);

    let mut emitter = Emitter {
        graph: &empty_graph,
        param_shapes,
        cte_names: HashMap::new(),
        emitted_ctes: HashSet::new(),
        needed_cols: HashMap::new(),
        order_plan: FilterJoinOrderPlan::default(),
        bindings: Vec::new(),
        next_alias: 0,
        window_over: None,
        cast_text_rows: HashSet::new(),
    };

    let wrap_assign = |col: &str, expr_sql: String| -> String {
        if let Some(ct) = custom_types.and_then(|m| m.get(col)) {
            format!("CAST({expr_sql} AS {})", quote_ident(ct))
        } else {
            expr_sql
        }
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
                        "PostgreSQL requires at least one conflict target column for `on_conflict` update (e.g. `on_conflict(:id, \\(existing, excluded) -> ...)`)".to_string(),
                    ));
                }
                if assignments.is_empty() {
                    return Ok(format!(" ON CONFLICT{target_sql} DO NOTHING"));
                }
                let mut rows = HashMap::new();
                rows.insert(*existing_row, table.to_string());
                rows.insert(*excluded_row, "excluded".to_string());
                emitter.cast_text_rows.insert(*existing_row);
                emitter.cast_text_rows.insert(*excluded_row);
                let mut set_parts = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    let rhs = emitter.emit_scalar(expr, &rows)?;
                    set_parts.push(format!("{} = {}", quote_ident(col), wrap_assign(col, rhs)));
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
            let mut s = if columns.is_empty() {
                format!("INSERT INTO {table_sql} DEFAULT VALUES")
            } else {
                let empty_rows = HashMap::new();
                let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                let mut vals_sql = Vec::with_capacity(values.len());
                for (col, val) in columns.iter().zip(values.iter()) {
                    let v = emitter.emit_scalar(val, &empty_rows)?;
                    vals_sql.push(wrap_assign(col, v));
                }
                format!(
                    "INSERT INTO {table_sql} ({}) VALUES ({})",
                    cols_sql.join(", "),
                    vals_sql.join(", ")
                )
            };
            if let Some(oc) = on_conflict {
                s.push_str(&emit_on_conflict(oc, &mut emitter, &plan.table)?);
            }
            s
        }
        ModPlanKind::InsertMany {
            columns,
            rows,
            on_conflict,
        } => {
            if rows.is_empty() {
                return Ok(None);
            }
            let mut s = if columns.is_empty() {
                if rows.len() == 1 {
                    format!("INSERT INTO {table_sql} DEFAULT VALUES")
                } else if let Some(first_col) = plan.row_type.fields.keys().next() {
                    let defaults = vec!["(DEFAULT)"; rows.len()].join(", ");
                    format!(
                        "INSERT INTO {table_sql} ({}) VALUES {defaults}",
                        quote_ident(first_col)
                    )
                } else {
                    return Err(DialectError(format!(
                        "cannot insert multiple empty rows into zero-column table `{}` in PostgreSQL",
                        plan.table
                    )));
                }
            } else {
                let empty_rows = HashMap::new();
                let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                let mut tuples_sql = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut vals_sql = Vec::with_capacity(row.len());
                    for (col, val) in columns.iter().zip(row.iter()) {
                        let v = emitter.emit_scalar(val, &empty_rows)?;
                        vals_sql.push(wrap_assign(col, v));
                    }
                    tuples_sql.push(format!("({})", vals_sql.join(", ")));
                }
                format!(
                    "INSERT INTO {table_sql} ({}) VALUES {}",
                    cols_sql.join(", "),
                    tuples_sql.join(", ")
                )
            };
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
            if columns.is_empty() {
                return Err(DialectError(format!(
                    "cannot lower INSERT ... SELECT with zero columns into `{}` in PostgreSQL",
                    plan.table
                )));
            }
            let sub = lower(source, param_shapes)?;
            emitter.bindings = sub.param_bindings;
            let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
            let select_sql: Vec<String> = columns
                .iter()
                .map(|c| wrap_assign(c, format!("_src.{}", quote_ident(c))))
                .collect();
            let mut s = format!(
                "INSERT INTO {table_sql} ({}) SELECT {} FROM ({}) AS _src",
                cols_sql.join(", "),
                select_sql.join(", "),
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
            emitter.cast_text_rows.insert(*row);
            for (pred_row, _) in predicates {
                rows.insert(*pred_row, plan.table.clone());
                emitter.cast_text_rows.insert(*pred_row);
            }
            let src_alias = from.as_ref().map(|f| {
                let alias = row_alias(f.source_row);
                rows.insert(f.source_row, alias.clone());
                alias
            });

            let mut set_parts = Vec::with_capacity(assignments.len());
            for (col, expr) in assignments {
                let rhs = emitter.emit_scalar(expr, &rows)?;
                set_parts.push(format!("{} = {}", quote_ident(col), wrap_assign(col, rhs)));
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
                    "TRUE".to_string()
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
                emitter.cast_text_rows.insert(*pred_row);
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
                    "TRUE".to_string()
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
        emitter.cast_text_rows.insert(ret.row);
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

/// Order-preservation metadata computed for `filter_join` and `exclude_join` nodes.
#[derive(Default)]
struct FilterJoinOrderPlan {
    /// `Sort` nodes whose inner `ORDER BY` subquery is elided because a downstream
    /// `filter_join`/`exclude_join` emits the `ORDER BY` flat with no intervening barrier.
    suppressed_sorts: HashSet<RelId>,
    /// `ORDER BY` keys emitted by each unsuppressed ordered `filter_join`/`exclude_join`.
    join_order_by: HashMap<RelId, Vec<SortKeyIr>>,
    /// Additional columns (real or hidden) that intermediate nodes must pass through in their
    /// `SELECT` list so a downstream `filter_join`/`exclude_join` can order by them.
    extra_passthrough: HashMap<RelId, BTreeSet<String>>,
    /// Hidden sort columns (`input_col -> output_alias`) appended to `Map`/`Window` projections
    /// when a sort key is dropped, overwritten, or already carried under a hidden alias.
    proj_extra_cols: HashMap<RelId, BTreeMap<String, String>>,
}

/// Plans flat vs. wrapped `ORDER BY` preservation across `filter_join` / `exclude_join` nodes,
/// propagating any sort key columns (including hidden aliases for keys dropped or overwritten by
/// `Map` or `Window`) from the nearest upstream `Sort` into each semi/anti-join's left input.
fn plan_filter_join_ordering(
    graph: &RelGraph,
    ref_counts: &HashMap<RelId, usize>,
    cte_names: &HashMap<RelId, String>,
) -> Result<FilterJoinOrderPlan, DialectError> {
    let mut plan = FilterJoinOrderPlan::default();
    let mut suppressed_join_orders: HashSet<RelId> = HashSet::new();
    let mut expanded_cache: HashMap<RelId, BTreeMap<String, ScalarIr>> = HashMap::new();
    let mut reserved_names: HashSet<String> = HashSet::new();
    let mut allocated_hidden: HashSet<String> = HashSet::new();
    let mut reserved_initialized = false;
    let mut next_hidden = 0u32;

    for raw_id in (0..graph.nodes.len()).rev() {
        let join_id = RelId(raw_id as u32);
        if !ref_counts.contains_key(&join_id) || suppressed_join_orders.contains(&join_id) {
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

        let mut path_rev: Vec<RelId> = Vec::new();
        let mut seen_barrier = false;
        let mut to_suppress_joins: Vec<RelId> = Vec::new();
        let mut suppress_sort = false;
        let mut found_sort: Option<(RelId, &[SortKeyIr])> = None;
        let mut cur = *left;
        loop {
            if cte_names.contains_key(&cur) {
                seen_barrier = true;
            }
            path_rev.push(cur);
            match &node(graph, cur).kind {
                RelNodeKind::Sort { keys, .. } => {
                    if !keys.is_empty() {
                        suppress_sort = !seen_barrier;
                        found_sort = Some((cur, keys.as_slice()));
                    }
                    break;
                }
                RelNodeKind::Filter { input, .. } | RelNodeKind::Map { input, .. } => {
                    cur = *input;
                }
                RelNodeKind::Join {
                    kind: JoinKind::Filter | JoinKind::Exclude,
                    left: inner_left,
                    ..
                } => {
                    if !seen_barrier {
                        to_suppress_joins.push(cur);
                    }
                    cur = *inner_left;
                }
                RelNodeKind::Limit { input, .. }
                | RelNodeKind::Offset { input, .. }
                | RelNodeKind::Distinct { input }
                | RelNodeKind::Window { input, .. } => {
                    seen_barrier = true;
                    cur = *input;
                }
                RelNodeKind::Scan { .. }
                | RelNodeKind::Join { .. }
                | RelNodeKind::GroupBy { .. }
                | RelNodeKind::Aggregate { .. }
                | RelNodeKind::SetOp { .. } => break,
            }
        }

        let Some((sort_id, sort_keys)) = found_sort else {
            continue;
        };
        if suppress_sort {
            plan.suppressed_sorts.insert(sort_id);
        }
        suppressed_join_orders.extend(to_suppress_joins);

        let mut out_keys = Vec::with_capacity(sort_keys.len());
        for key in sort_keys {
            let mut cur_col = key.field.clone();
            for &step_id in path_rev.iter().rev() {
                match &node(graph, step_id).kind {
                    RelNodeKind::Sort { .. } => {
                        if !plan.suppressed_sorts.contains(&step_id) {
                            plan.extra_passthrough
                                .entry(step_id)
                                .or_default()
                                .insert(cur_col.clone());
                        }
                    }
                    RelNodeKind::Filter { .. }
                    | RelNodeKind::Limit { .. }
                    | RelNodeKind::Offset { .. }
                    | RelNodeKind::Distinct { .. }
                    | RelNodeKind::Join {
                        kind: JoinKind::Filter | JoinKind::Exclude,
                        ..
                    } => {
                        plan.extra_passthrough
                            .entry(step_id)
                            .or_default()
                            .insert(cur_col.clone());
                    }
                    RelNodeKind::Map { row, proj, .. } | RelNodeKind::Window { row, proj, .. } => {
                        let fields = match expanded_cache.entry(step_id) {
                            Entry::Occupied(e) => e.into_mut(),
                            Entry::Vacant(e) => e.insert(expand_record(proj)?),
                        };
                        let is_verbatim = matches!(
                            fields.get(&cur_col).map(|e| &e.kind),
                            Some(ScalarIrKind::Col { row: r, field }) if r == row && field == &cur_col
                        );
                        if is_verbatim {
                            plan.extra_passthrough
                                .entry(step_id)
                                .or_default()
                                .insert(cur_col.clone());
                        } else if let Some(existing) = plan
                            .proj_extra_cols
                            .get(&step_id)
                            .and_then(|m| m.get(&cur_col))
                        {
                            cur_col = existing.clone();
                        } else if allocated_hidden.contains(&cur_col) {
                            plan.proj_extra_cols
                                .entry(step_id)
                                .or_default()
                                .insert(cur_col.clone(), cur_col.clone());
                        } else {
                            if !reserved_initialized {
                                for n in &graph.nodes {
                                    if let Type::Record(r) = &n.row_type {
                                        reserved_names.extend(r.fields.keys().cloned());
                                    }
                                }
                                reserved_names.insert("__empty".to_string());
                                reserved_initialized = true;
                            }
                            let hidden = loop {
                                let candidate = format!("__rpcql_sort_{next_hidden}");
                                next_hidden += 1;
                                if reserved_names.insert(candidate.clone()) {
                                    break candidate;
                                }
                            };
                            allocated_hidden.insert(hidden.clone());
                            plan.proj_extra_cols
                                .entry(step_id)
                                .or_default()
                                .insert(cur_col, hidden.clone());
                            cur_col = hidden;
                        }
                    }
                    _ => unreachable!("non-order-preserving node on filter_join sort path"),
                }
            }
            out_keys.push(SortKeyIr {
                field: cur_col,
                dir: key.dir,
                unknowns: key.unknowns,
            });
        }
        plan.join_order_by.insert(join_id, out_keys);
    }

    Ok(plan)
}

struct Emitter<'a> {
    graph: &'a RelGraph,
    param_shapes: &'a [ParamShape],
    cte_names: HashMap<RelId, String>,
    emitted_ctes: HashSet<RelId>,
    needed_cols: HashMap<RelId, BTreeSet<String>>,
    order_plan: FilterJoinOrderPlan,
    bindings: Vec<ParamBinding>,
    next_alias: u32,
    window_over: Option<String>,
    /// Rows referencing a raw PostgreSQL table directly (not wrapped in a `select_scan_cols`
    /// subquery), so `text`-mapped columns (including ENUMs) are cast to `TEXT`.
    cast_text_rows: HashSet<RowId>,
}

impl<'a> Emitter<'a> {
    fn fresh_alias(&mut self) -> String {
        let id = self.next_alias;
        self.next_alias += 1;
        format!("_s{id}")
    }

    fn node_cols(&self, id: RelId) -> Vec<String> {
        self.needed_cols
            .get(&id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn emitted_cols(&self, id: RelId) -> Vec<String> {
        if self.order_plan.suppressed_sorts.contains(&id)
            && let RelNodeKind::Sort { input, .. } = &node(self.graph, id).kind
        {
            return self.emitted_cols(*input);
        }
        let extra_pass = self.order_plan.extra_passthrough.get(&id);
        let extra_proj = self.order_plan.proj_extra_cols.get(&id);
        if extra_pass.is_none() && extra_proj.is_none() {
            return self.node_cols(id);
        }
        let mut out = self.needed_cols.get(&id).cloned().unwrap_or_default();
        if let Some(pass) = extra_pass {
            out.extend(pass.iter().cloned());
        }
        if let Some(proj) = extra_proj {
            out.extend(proj.values().cloned());
        }
        out.into_iter().collect()
    }

    fn is_ordered(&self, id: RelId) -> bool {
        match &node(self.graph, id).kind {
            RelNodeKind::Sort { keys, .. } => !keys.is_empty(),
            RelNodeKind::Filter { input, .. }
            | RelNodeKind::Map { input, .. }
            | RelNodeKind::Limit { input, .. }
            | RelNodeKind::Offset { input, .. }
            | RelNodeKind::Distinct { input }
            | RelNodeKind::Window { input, .. } => self.is_ordered(*input),
            RelNodeKind::Join {
                kind: JoinKind::Filter | JoinKind::Exclude,
                left,
                ..
            } => self.is_ordered(*left),
            RelNodeKind::Scan { .. }
            | RelNodeKind::Join { .. }
            | RelNodeKind::GroupBy { .. }
            | RelNodeKind::Aggregate { .. }
            | RelNodeKind::SetOp { .. } => false,
        }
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
                None => select_cols_plain(&self.emitted_cols(id)),
            };
            return Ok(format!("SELECT {select} FROM {}", quote_ident(name)));
        }
        let inner = self.emit_node_inline(id)?;
        if let Some(cols) = only_cols {
            let full = self.emitted_cols(id);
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
        let cols = self.emitted_cols(id);
        let col_set: HashSet<&str> = cols.iter().map(String::as_str).collect();
        match &n.kind {
            RelNodeKind::Scan { table } => {
                let select = select_scan_cols(&cols, &n.row_type);
                Ok(format!("SELECT {select} FROM {}", quote_ident(table)))
            }
            RelNodeKind::Filter { input, row, pred } => {
                let alias = row_alias(*row);
                let sub = self.emit_node_ref(*input, None)?;
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let where_sql = self.emit_scalar(pred, &rows)?;
                let select = select_cols_qualified(&alias, &cols);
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
                let extra = self.order_plan.proj_extra_cols.get(&id).cloned();
                let select = self.emit_select_map_with_extra(
                    &fields,
                    &col_set,
                    &rows,
                    extra.as_ref().map(|m| (alias.as_str(), m)),
                )?;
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
                    let select = select_cols_qualified(&l_alias, &cols);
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
                    if let Some(order_keys) = self.order_plan.join_order_by.get(&id) {
                        let _ = write!(out, " ORDER BY {}", format_order_by(&l_alias, order_keys));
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
                    cols.iter()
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
                        .collect::<Vec<_>>()
                        .join(", ")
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
                let extra = self.order_plan.proj_extra_cols.get(&id).cloned();
                let prev_over = self.window_over.replace(parts.join(" "));
                let select_res = self.emit_select_map_with_extra(
                    &fields,
                    &col_set,
                    &rows,
                    extra.as_ref().map(|m| (alias.as_str(), m)),
                );
                self.window_over = prev_over;
                let select = select_res?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Sort { input, keys } => {
                if self.order_plan.suppressed_sorts.contains(&id) {
                    return self.emit_node_ref(*input, None);
                }
                let alias = self.fresh_alias();
                let sub = self.emit_node_ref(*input, None)?;
                let select = select_cols_qualified(&alias, &cols);
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {} ORDER BY {}",
                    quote_ident(&alias),
                    format_order_by(&alias, keys)
                ))
            }
            RelNodeKind::Limit { input, count } => {
                let alias = self.fresh_alias();
                let sub = self.emit_node_ref(*input, Some(&cols))?;
                Ok(format!(
                    "SELECT * FROM ({sub}) AS {} LIMIT {count}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Offset { input, count } => {
                let alias = self.fresh_alias();
                let sub = self.emit_node_ref(*input, Some(&cols))?;
                Ok(format!(
                    "SELECT * FROM ({sub}) AS {} OFFSET {count}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Distinct { input } => {
                let all_cols = record_columns(&n.row_type);
                let extra: Vec<String> = self
                    .order_plan
                    .extra_passthrough
                    .get(&id)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                let sub = self.emit_node_ref(*input, None)?;
                if all_cols.is_empty() {
                    let alias = self.fresh_alias();
                    if extra.is_empty() {
                        return Ok(format!(
                            "SELECT DISTINCT 1 AS \"__empty\" FROM ({sub}) AS {}",
                            quote_ident(&alias)
                        ));
                    }
                    let extra_sel = select_cols_qualified(&alias, &extra);
                    return Ok(format!(
                        "SELECT {extra_sel} FROM ({sub}) AS {} LIMIT 1",
                        quote_ident(&alias)
                    ));
                }
                if self.is_ordered(*input) {
                    let inner_a = self.fresh_alias();
                    let mid_a = self.fresh_alias();
                    let outer_a = self.fresh_alias();
                    let inner_aq = quote_ident(&inner_a);
                    let mid_aq = quote_ident(&mid_a);
                    let outer_aq = quote_ident(&outer_a);
                    let mut carry_cols = all_cols.clone();
                    for c in &extra {
                        if !carry_cols.iter().any(|existing| existing == c) {
                            carry_cols.push(c.clone());
                        }
                    }
                    let mut ord_col = "__rpcql_ord".to_string();
                    let mut suffix = 0u32;
                    while carry_cols.iter().any(|c| c == &ord_col) {
                        suffix += 1;
                        ord_col = format!("__rpcql_ord_{suffix}");
                    }
                    let ord_q = quote_ident(&ord_col);
                    let inner_sel = select_cols_qualified(&inner_a, &carry_cols);
                    let mid_sel = select_cols_qualified(&mid_a, &carry_cols);
                    let mid_keys: Vec<String> = all_cols
                        .iter()
                        .map(|c| format!("{mid_aq}.{}", quote_ident(c)))
                        .collect();
                    let mid_keys_sql = mid_keys.join(", ");
                    let outer_sel = select_cols_qualified(&outer_a, &cols);
                    Ok(format!(
                        "SELECT {outer_sel} FROM (SELECT DISTINCT ON ({mid_keys_sql}) {mid_sel}, {mid_aq}.{ord_q} AS {ord_q} FROM (SELECT {inner_sel}, ROW_NUMBER() OVER () AS {ord_q} FROM ({sub}) AS {inner_aq}) AS {mid_aq} ORDER BY {mid_keys_sql}, {mid_aq}.{ord_q} ASC) AS {outer_aq} ORDER BY {outer_aq}.{ord_q} ASC"
                    ))
                } else {
                    let alias = self.fresh_alias();
                    let select_all = select_cols_qualified(&alias, &all_cols);
                    let distinct_sql = format!(
                        "SELECT DISTINCT {select_all} FROM ({sub}) AS {}",
                        quote_ident(&alias)
                    );
                    if cols == all_cols {
                        Ok(distinct_sql)
                    } else {
                        let outer = self.fresh_alias();
                        let select_out = select_cols_qualified(&outer, &cols);
                        Ok(format!(
                            "SELECT {select_out} FROM ({distinct_sql}) AS {}",
                            quote_ident(&outer)
                        ))
                    }
                }
            }
            RelNodeKind::SetOp { kind, left, right } => {
                let la = self.fresh_alias();
                let ra = self.fresh_alias();
                let branch_cols: Option<&[String]> = if matches!(kind, SetOpKind::UnionAll) {
                    Some(&cols)
                } else {
                    None
                };
                let all_cols = record_columns(&n.row_type);
                let req = branch_cols.unwrap_or(&all_cols);
                let l_sub = self.emit_node_ref(*left, Some(req))?;
                let r_sub = self.emit_node_ref(*right, Some(req))?;
                let op = match kind {
                    SetOpKind::Union => "UNION",
                    SetOpKind::UnionAll => "UNION ALL",
                    SetOpKind::Intersect => "INTERSECT",
                    SetOpKind::Except => "EXCEPT",
                };
                // PostgreSQL requires explicit aliases on subqueries in FROM.
                Ok(format!(
                    "SELECT * FROM ({l_sub}) AS {} {op} SELECT * FROM ({r_sub}) AS {}",
                    quote_ident(&la),
                    quote_ident(&ra)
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
        self.emit_select_map_with_extra(fields, keep, rows, None)
    }

    fn emit_select_map_with_extra(
        &mut self,
        fields: &BTreeMap<String, ScalarIr>,
        keep: &HashSet<&str>,
        rows: &HashMap<RowId, String>,
        extra: Option<(&str, &BTreeMap<String, String>)>,
    ) -> Result<String, DialectError> {
        let extra_len = extra.map_or(0, |(_, m)| m.len());
        let mut parts = Vec::with_capacity(fields.len() + extra_len);
        for (name, expr) in fields {
            if !keep.contains(name.as_str()) {
                continue;
            }
            let e = self.emit_scalar(expr, rows)?;
            parts.push(format!("{e} AS {}", quote_ident(name)));
        }
        if let Some((alias, mapping)) = extra {
            let aq = quote_ident(alias);
            for (src, dst) in mapping {
                parts.push(format!("{aq}.{} AS {}", quote_ident(src), quote_ident(dst)));
            }
        }
        if parts.is_empty() {
            return Ok("1 AS \"__empty\"".to_string());
        }
        Ok(parts.join(", "))
    }

    fn push_param(&mut self, binding: ParamBinding) -> String {
        self.bindings.push(binding);
        format!("${}", self.bindings.len())
    }

    fn emit_scalar(
        &mut self,
        s: &ScalarIr,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        match &s.kind {
            ScalarIrKind::Literal(lit) => Ok(match lit {
                Literal::Int(i) => i.to_string(),
                Literal::Float(f) => {
                    if f.is_nan() {
                        "'NaN'::float8".to_string()
                    } else if f.is_infinite() {
                        if f.is_sign_positive() {
                            "'Infinity'::float8".to_string()
                        } else {
                            "'-Infinity'::float8".to_string()
                        }
                    } else {
                        format!("{f:?}")
                    }
                }
                Literal::String(st) => format!("'{}'", st.replace('\'', "''")),
                Literal::Bool(true) => "TRUE".to_string(),
                Literal::Bool(false) => "FALSE".to_string(),
                Literal::Unknown | Literal::Unit => "NULL".to_string(),
            }),
            ScalarIrKind::Col { row, field } => {
                let alias = rows.get(row).ok_or_else(|| {
                    DialectError(format!("unbound row {row:?} during SQL lowering"))
                })?;
                let qual = format!("{}.{}", quote_ident(alias), quote_ident(field));
                let is_text = matches!(
                    s.ty.unwrap_maybe(),
                    Type::Scalar(sc) if sc.as_str() == "text"
                );
                if self.cast_text_rows.contains(row) && is_text {
                    Ok(format!("CAST({qual} AS TEXT)"))
                } else {
                    Ok(qual)
                }
            }
            ScalarIrKind::Param(idx) => {
                let ph = self.push_param(ParamBinding::Whole(*idx));
                if let Some(pg_ty) = explicit_param_cast(&s.ty) {
                    Ok(format!("CAST({ph} AS {pg_ty})"))
                } else {
                    Ok(ph)
                }
            }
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
                        if matches!(s.ty.unwrap_maybe(), Type::Scalar(sc) if sc.as_str() == "float8")
                        {
                            format!(
                                "CAST(MOD(CAST(CAST(({l}) AS DOUBLE PRECISION) AS NUMERIC), CAST(CAST(({r}) AS DOUBLE PRECISION) AS NUMERIC)) AS DOUBLE PRECISION)"
                            )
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
                    return Ok("FALSE".to_string());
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
                    return Ok("FALSE".to_string());
                }
                let e = self.emit_scalar(expr, rows)?;
                let ph = self.push_param(ParamBinding::Whole(*param));
                let elem_ty = pg_sql_type(&expr.ty);
                if matches!(expr.ty.unwrap_maybe(), Type::Scalar(s) if s.as_str() == "text") {
                    Ok(format!("(CAST(({e}) AS TEXT) = ANY(CAST({ph} AS TEXT[])))"))
                } else {
                    Ok(format!("(({e}) = ANY(CAST({ph} AS {elem_ty}[])))"))
                }
            }
            ScalarIrKind::IsUnknown(expr) => {
                let e = self.emit_scalar(expr, rows)?;
                Ok(format!("(({e}) IS NULL)"))
            }
            ScalarIrKind::Cast { expr, target } => {
                let e = self.emit_scalar(expr, rows)?;
                let sql_ty = crate::codegen::pg_sql_type(&rpcql_core::Type::Scalar(target.clone()));
                Ok(format!("CAST(({e}) AS {sql_ty})"))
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
                } else if name == "ilike" && parts.len() == 2 {
                    Ok(format!("(({}) ILIKE ({}))", parts[0], parts[1]))
                } else if name == "current_date" && parts.is_empty() {
                    Ok("CURRENT_DATE".to_string())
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
                let expr = if let Some(over) = &self.window_over {
                    format!("{call} OVER ({over})")
                } else {
                    call
                };
                // PostgreSQL returns `numeric` for `SUM(bigint)` and `AVG(bigint/int4/int2)`;
                // cast back to the dialect-declared `rpcql` result type so integer parameters,
                // float8 parameters, and integer division match compile-time typing.
                let cast_ty = match kind {
                    AggKind::Sum if s.ty.unwrap_maybe().is_int() => Some("BIGINT"),
                    AggKind::Avg
                        if matches!(s.ty.unwrap_maybe(), Type::Scalar(sc) if sc.as_str() == "float8")
                            && arg.as_ref().is_some_and(|a| a.ty.unwrap_maybe().is_int()) =>
                    {
                        Some("DOUBLE PRECISION")
                    }
                    _ => None,
                };
                if let Some(pg_ty) = cast_ty {
                    Ok(format!("CAST({expr} AS {pg_ty})"))
                } else {
                    Ok(expr)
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

fn explicit_param_cast(ty: &Type) -> Option<String> {
    if ty.is_maybe() {
        return Some(pg_sql_type(ty));
    }
    match ty {
        // Non-null `text` stays uncast: PostgreSQL defaults bare `$N` to `text` (OID 25),
        // `rpcql-pg-ext` already passes `TEXTOID`, and `text`-mapped columns and ENUM writes
        // already emit explicit casts (`CAST(... AS TEXT)` / `CAST(... AS "<enum>")`).
        // All other scalars are explicitly cast so bare `$N` in `SELECT` (or against narrower
        // columns such as `int4`/`float4`) does not cause PostgreSQL to infer `text` (or a
        // narrower type) and reject typed bindings like `i64`/`bool`/`f64`/`&[u8]`.
        Type::Scalar(s) if s.as_str() == "text" => None,
        Type::Scalar(_) => Some(pg_sql_type(ty)),
        _ => None,
    }
}

fn select_scan_cols(cols: &[String], row_type: &Type) -> String {
    if cols.is_empty() {
        return "1 AS \"__empty\"".to_string();
    }
    let fields = match row_type {
        Type::Record(r) => Some(&r.fields),
        _ => None,
    };
    cols.iter()
        .map(|c| {
            let is_text = fields
                .and_then(|f| f.get(c))
                .is_some_and(|t| matches!(t.unwrap_maybe(), Type::Scalar(s) if s.as_str() == "text"));
            if is_text {
                // Cast `text`-mapped columns (including PostgreSQL ENUMs and `varchar`) so
                // `TEXTOID` SPI parameters work uniformly; Postgres strips `text::text`.
                format!("CAST({} AS TEXT) AS {}", quote_ident(c), quote_ident(c))
            } else {
                quote_ident(c)
            }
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

fn format_order_by(alias: &str, keys: &[SortKeyIr]) -> String {
    let aq = quote_ident(alias);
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
            format!("{aq}.{} {dir} {nulls}", quote_ident(&k.field))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn row_alias(row: RowId) -> String {
    format!("_r{}", row.0)
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

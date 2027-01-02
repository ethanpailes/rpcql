use crate::dialect::MysqlFlavor;
use rpcql_core::{
    AggKind, BinOp, DialectError, JoinKind, Literal, ModPlan, ModPlanKind, OnConflictAction,
    OnConflictClause, ParamBinding, ParamShape, RelGraph, RelId, RelNode, RelNodeKind, RowId,
    ScalarIr, ScalarIrKind, SetOpKind, SortDir, SortKeyIr, SqlQuery, Type, UnOp, UnknownsOrder,
    WindowFnKind, compute_needed_cols, expand_record,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

/// Lowers a callback-free `RelGraph` into parameterized MySQL 8+ SQL (`?` placeholders).
pub fn lower(graph: &RelGraph, param_shapes: &[ParamShape]) -> Result<SqlQuery, DialectError> {
    lower_with_flavor(graph, param_shapes, crate::dialect::MysqlFlavor::Mysql)
}

/// Lowers a callback-free `RelGraph` into parameterized MySQL or MariaDB SQL (`?` placeholders).
pub(crate) fn lower_with_flavor(
    graph: &RelGraph,
    param_shapes: &[ParamShape],
    flavor: MysqlFlavor,
) -> Result<SqlQuery, DialectError> {
    let mut bindings = Vec::new();
    let mut next_alias = 0;
    let sql = lower_query_sql(graph, param_shapes, flavor, &mut bindings, &mut next_alias)?;
    finalize_sql(sql, &bindings)
}

fn lower_query_sql(
    graph: &RelGraph,
    param_shapes: &[ParamShape],
    flavor: MysqlFlavor,
    bindings: &mut Vec<ParamBinding>,
    next_alias: &mut u32,
) -> Result<String, DialectError> {
    let mut sql = lower_graph_sql(
        graph,
        param_shapes,
        flavor,
        graph.row_lock.is_some(),
        bindings,
        next_alias,
    )?;
    if let Some(lock) = graph.row_lock {
        match (lock.mode, lock.wait, flavor) {
            (rpcql_core::RowLockMode::Update, rpcql_core::RowLockWait::Wait, _) => {
                sql.push_str(" FOR UPDATE");
            }
            (rpcql_core::RowLockMode::Update, rpcql_core::RowLockWait::NoWait, _) => {
                sql.push_str(" FOR UPDATE NOWAIT");
            }
            (rpcql_core::RowLockMode::Update, rpcql_core::RowLockWait::SkipLocked, _) => {
                sql.push_str(" FOR UPDATE SKIP LOCKED");
            }
            (
                rpcql_core::RowLockMode::Share,
                rpcql_core::RowLockWait::Wait,
                crate::dialect::MysqlFlavor::Mysql,
            ) => sql.push_str(" FOR SHARE"),
            (
                rpcql_core::RowLockMode::Share,
                rpcql_core::RowLockWait::NoWait,
                crate::dialect::MysqlFlavor::Mysql,
            ) => sql.push_str(" FOR SHARE NOWAIT"),
            (
                rpcql_core::RowLockMode::Share,
                rpcql_core::RowLockWait::SkipLocked,
                crate::dialect::MysqlFlavor::Mysql,
            ) => sql.push_str(" FOR SHARE SKIP LOCKED"),
            (
                rpcql_core::RowLockMode::Share,
                rpcql_core::RowLockWait::Wait,
                crate::dialect::MysqlFlavor::Mariadb,
            ) => sql.push_str(" LOCK IN SHARE MODE"),
            (
                rpcql_core::RowLockMode::Share,
                rpcql_core::RowLockWait::NoWait | rpcql_core::RowLockWait::SkipLocked,
                crate::dialect::MysqlFlavor::Mariadb,
            ) => {
                return Err(DialectError(
                    "MariaDB `LOCK IN SHARE MODE` does not support `nowait` / `skip_locked` (use `lock_for_update` or bare `lock_for_share()`)"
                        .to_string(),
                ));
            }
        }
    }
    Ok(sql)
}

fn lower_graph_sql(
    graph: &RelGraph,
    param_shapes: &[ParamShape],
    flavor: MysqlFlavor,
    flatten_for_lock: bool,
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

    let mut needed_cols = compute_needed_cols(graph)?;
    let fj_orders =
        compute_filter_join_orders(graph, &ref_counts, &cte_names, &mut needed_cols)?;

    let mut emitter = Emitter {
        graph,
        param_shapes,
        flavor,
        cte_names,
        emitted_ctes: HashSet::new(),
        needed_cols,
        filter_join_orders: fj_orders.orders,
        suppressed_sorts: fj_orders.suppressed_sorts,
        extra_map_cols: fj_orders.extra_map_cols,
        bindings: std::mem::take(bindings),
        next_alias: *next_alias,
        window_over: None,
        excluded_row: None,
        saved_row_cols: None,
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

    let root_sql = if flatten_for_lock && cte_ids.is_empty() {
        match emitter.try_emit_flat_locked_root(graph.root)? {
            Some(flat) => flat,
            None => emitter.emit_node_ref(graph.root, None)?,
        }
    } else {
        emitter.emit_node_ref(graph.root, None)?
    };
    sql.push_str(&root_sql);
    *bindings = emitter.bindings;
    *next_alias = emitter.next_alias;
    Ok(sql)
}

fn graph_scans_table(graph: &RelGraph, target_table: &str) -> bool {
    let mut stack = vec![graph.root];
    let mut visited = HashSet::new();
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        match &node(graph, id).kind {
            RelNodeKind::Scan { table } => {
                if table.eq_ignore_ascii_case(target_table) {
                    return true;
                }
            }
            RelNodeKind::Filter { input, .. }
            | RelNodeKind::Map { input, .. }
            | RelNodeKind::GroupBy { input, .. }
            | RelNodeKind::Aggregate { input, .. }
            | RelNodeKind::Window { input, .. }
            | RelNodeKind::Sort { input, .. }
            | RelNodeKind::Limit { input, .. }
            | RelNodeKind::Offset { input, .. }
            | RelNodeKind::Distinct { input } => stack.push(*input),
            RelNodeKind::Join { left, right, .. } | RelNodeKind::SetOp { left, right, .. } => {
                stack.push(*left);
                stack.push(*right);
            }
        }
    }
    false
}

/// MySQL 8 raises `ERROR 1093` when an `UPDATE` or `DELETE` subquery references the target table
/// directly (or after `derived_merge` flattens a derived table). Materializing through a
/// `NO_MERGE`-hinted wrapper avoids the error while leaving MariaDB untouched.
fn maybe_wrap_self_ref(
    sub_sql: String,
    graph: &RelGraph,
    target_table: &str,
    flavor: crate::dialect::MysqlFlavor,
    next_alias: &mut u32,
) -> String {
    if flavor == crate::dialect::MysqlFlavor::Mysql && graph_scans_table(graph, target_table) {
        let alias = format!("__mat_{}", *next_alias);
        *next_alias += 1;
        format!("SELECT /*+ NO_MERGE({alias}) */ * FROM ({sub_sql}) AS `{alias}`")
    } else {
        sub_sql
    }
}

fn emit_mod_exists_filters(
    exists_filters: &[rpcql_core::ModExistsFilter],
    table: &str,
    flavor: crate::dialect::MysqlFlavor,
    param_shapes: &[ParamShape],
    emitter: &mut Emitter<'_>,
    rows: &mut HashMap<RowId, String>,
    pred_parts: &mut Vec<String>,
) -> Result<(), DialectError> {
    for ef in exists_filters {
        let mut bindings = std::mem::take(&mut emitter.bindings);
        let sub_sql = lower_graph_sql(
            &ef.source,
            param_shapes,
            flavor,
            false,
            &mut bindings,
            &mut emitter.next_alias,
        )?;
        emitter.bindings = bindings;
        let sub_sql =
            maybe_wrap_self_ref(sub_sql, &ef.source, table, flavor, &mut emitter.next_alias);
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

/// Lowers a `ModPlan` into parameterized MySQL 8+ SQL (`?` placeholders), returning
/// `Ok(None)` for a no-op modification (a dynamically composed `update` assigning zero columns,
/// an empty `InsertMany`, or `ModPlanKind::Noop`).
///
/// Rejects `.returning(...)` because MySQL does not support `INSERT`/`UPDATE ... RETURNING`.
pub fn lower_mod(
    plan: &ModPlan,
    param_shapes: &[ParamShape],
) -> Result<Option<SqlQuery>, DialectError> {
    lower_mod_with_flavor(plan, param_shapes, crate::dialect::MysqlFlavor::Mysql)
}

pub(crate) fn lower_mod_with_flavor(
    plan: &ModPlan,
    param_shapes: &[ParamShape],
    flavor: crate::dialect::MysqlFlavor,
) -> Result<Option<SqlQuery>, DialectError> {
    if plan.returning.is_some() {
        return Err(DialectError(
            "MySQL does not support `INSERT`/`UPDATE ... RETURNING`".to_string(),
        ));
    }

    let empty_graph = RelGraph {
        nodes: Vec::new(),
        root: RelId(0),
        row_lock: None,
    };
    let table_sql = quote_ident(&plan.table);
    let mut emitter = Emitter {
        graph: &empty_graph,
        param_shapes,
        flavor,
        cte_names: HashMap::new(),
        emitted_ctes: HashSet::new(),
        needed_cols: HashMap::new(),
        filter_join_orders: HashMap::new(),
        suppressed_sorts: HashSet::new(),
        extra_map_cols: HashMap::new(),
        bindings: Vec::new(),
        next_alias: 0,
        window_over: None,
        excluded_row: None,
        saved_row_cols: None,
    };

    let format_on_conflict = |oc: Option<&OnConflictClause>,
                              emitter: &mut Emitter<'_>,
                              table: &str,
                              row_type: &rpcql_core::RecordType,
                              inserted_columns: &[String]|
     -> Result<String, DialectError> {
        let Some(oc) = oc else {
            return Ok(String::new());
        };
        if !oc.target.is_empty() {
            return Err(DialectError(
                "MySQL does not support column-targeted `on_conflict(:col, ...)`; omit target columns (`on_conflict(...)`) to handle any PRIMARY KEY or UNIQUE conflict".to_string(),
            ));
        }
        let noop_update = || -> Result<String, DialectError> {
            let col = inserted_columns
                .iter()
                .find(|c| !plan.generated.contains(*c))
                .or_else(|| {
                    row_type
                        .fields
                        .keys()
                        .find(|c| !plan.generated.contains(*c))
                })
                .ok_or_else(|| {
                    DialectError(format!(
                        "MySQL `on_conflict()` requires at least one non-generated column on table `{table}`"
                    ))
                })?;
            let col_sql = quote_ident(col);
            Ok(format!(" ON DUPLICATE KEY UPDATE {col_sql} = {table_sql}.{col_sql}"))
        };
        match &oc.action {
            OnConflictAction::DoNothing => noop_update(),
            OnConflictAction::DoUpdate {
                existing_row,
                excluded_row,
                assignments,
            } => {
                if assignments.is_empty() {
                    return noop_update();
                }
                let mut rows = HashMap::new();
                rows.insert(*existing_row, table.to_string());
                let prev_excl = emitter.excluded_row.replace(*excluded_row);
                let set_res = emit_assignments(
                    emitter,
                    table,
                    row_type,
                    *existing_row,
                    assignments,
                    &rows,
                    false,
                );
                emitter.excluded_row = prev_excl;
                let set_parts = set_res?;
                Ok(format!(" ON DUPLICATE KEY UPDATE {}", set_parts.join(", ")))
            }
        }
    };

    let sql = match &plan.kind {
        ModPlanKind::InsertValues {
            columns,
            values,
            on_conflict,
        } => {
            let body = if columns.is_empty() {
                "() VALUES ()".to_string()
            } else {
                let empty_rows = HashMap::new();
                let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                let mut vals_sql = Vec::with_capacity(values.len());
                for val in values {
                    vals_sql.push(emitter.emit_scalar(val, &empty_rows)?);
                }
                format!("({}) VALUES ({})", cols_sql.join(", "), vals_sql.join(", "))
            };
            let suffix = format_on_conflict(
                on_conflict.as_ref(),
                &mut emitter,
                &plan.table,
                &plan.row_type,
                columns,
            )?;
            format!("INSERT INTO {table_sql} {body}{suffix}")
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
            let suffix = format_on_conflict(
                on_conflict.as_ref(),
                &mut emitter,
                &plan.table,
                &plan.row_type,
                columns,
            )?;
            format!(
                "INSERT INTO {table_sql} ({}) VALUES {}{suffix}",
                cols_sql.join(", "),
                tuples_sql.join(", ")
            )
        }
        ModPlanKind::InsertRel {
            columns,
            source,
            on_conflict,
        } => {
            if columns.is_empty() {
                return Err(DialectError(
                    "MySQL does not support `INSERT INTO ... SELECT` with zero columns".to_string(),
                ));
            }
            let sub_sql = lower_query_sql(
                source,
                param_shapes,
                flavor,
                &mut emitter.bindings,
                &mut emitter.next_alias,
            )?;
            let cols_sql: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
            let select_sql: Vec<String> = columns
                .iter()
                .map(|c| format!("`_src`.{}", quote_ident(c)))
                .collect();
            let suffix = format_on_conflict(
                on_conflict.as_ref(),
                &mut emitter,
                &plan.table,
                &plan.row_type,
                columns,
            )?;
            format!(
                "INSERT INTO {table_sql} ({}) SELECT {} FROM ({sub_sql}) AS `_src`{suffix}",
                cols_sql.join(", "),
                select_sql.join(", "),
            )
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

            if let Some(f) = from {
                let src_alias = row_alias(f.source_row);
                rows.insert(f.source_row, src_alias.clone());
                let mut bindings = std::mem::take(&mut emitter.bindings);
                let sub_sql = lower_graph_sql(
                    &f.source,
                    param_shapes,
                    flavor,
                    false,
                    &mut bindings,
                    &mut emitter.next_alias,
                )?;
                emitter.bindings = bindings;
                let sub_sql = maybe_wrap_self_ref(
                    sub_sql,
                    &f.source,
                    &plan.table,
                    flavor,
                    &mut emitter.next_alias,
                );
                let on_sql = emitter.emit_scalar(&f.pred, &rows)?;

                let set_parts = emit_assignments(
                    &mut emitter,
                    &plan.table,
                    &plan.row_type,
                    *row,
                    assignments,
                    &rows,
                    true,
                )?;

                let mut pred_parts = Vec::with_capacity(predicates.len() + exists_filters.len());
                for (_, pred) in predicates {
                    let p = emitter.emit_scalar(pred, &rows)?;
                    pred_parts.push(format!("({p})"));
                }
                emit_mod_exists_filters(
                    exists_filters,
                    &plan.table,
                    flavor,
                    param_shapes,
                    &mut emitter,
                    &mut rows,
                    &mut pred_parts,
                )?;
                let where_clause = if pred_parts.is_empty() {
                    String::new()
                } else {
                    format!(" WHERE {}", pred_parts.join(" AND "))
                };
                format!(
                    "UPDATE {table_sql} INNER JOIN ({sub_sql}) AS {} ON ({on_sql}) SET {}{where_clause}",
                    quote_ident(&src_alias),
                    set_parts.join(", ")
                )
            } else {
                let set_parts = emit_assignments(
                    &mut emitter,
                    &plan.table,
                    &plan.row_type,
                    *row,
                    assignments,
                    &rows,
                    false,
                )?;

                let mut pred_parts = Vec::with_capacity(predicates.len() + exists_filters.len());
                for (_, pred) in predicates {
                    let p = emitter.emit_scalar(pred, &rows)?;
                    pred_parts.push(format!("({p})"));
                }
                emit_mod_exists_filters(
                    exists_filters,
                    &plan.table,
                    flavor,
                    param_shapes,
                    &mut emitter,
                    &mut rows,
                    &mut pred_parts,
                )?;
                format!(
                    "UPDATE {table_sql} SET {} WHERE {}",
                    set_parts.join(", "),
                    if pred_parts.is_empty() {
                        "TRUE".to_string()
                    } else {
                        pred_parts.join(" AND ")
                    }
                )
            }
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
                flavor,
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

    finalize_sql(sql, &emitter.bindings).map(Some)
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
struct FilterJoinOrderPlan {
    orders: HashMap<RelId, Vec<SortKeyIr>>,
    suppressed_sorts: HashSet<RelId>,
    extra_map_cols: HashMap<RelId, BTreeMap<String, String>>,
}

/// Preserves upstream `Sort` order across `filter_join` / `exclude_join` (`EXISTS` / `NOT EXISTS`).
/// When no `Limit`, `Offset`, `Distinct`, `Window`, or CTE boundary separates the `Sort` from a
/// semi/anti join, the inner `Sort` (and any intermediate semi/anti join's `ORDER BY`) is
/// suppressed so the outermost join emits a single flat `ORDER BY`. When a boundary is present,
/// the inner `Sort` stays intact and the join re-emits `ORDER BY`, threading sort keys through
/// `needed_cols` and injecting collision-free hidden aliases into intervening `Map` / `Window`
/// projections that drop or overwrite a sort key.
fn compute_filter_join_orders(
    graph: &RelGraph,
    ref_counts: &HashMap<RelId, usize>,
    cte_names: &HashMap<RelId, String>,
    needed_cols: &mut HashMap<RelId, BTreeSet<String>>,
) -> Result<FilterJoinOrderPlan, DialectError> {
    let mut plan = FilterJoinOrderPlan::default();
    let has_semi_or_anti = (0..graph.nodes.len()).any(|raw_id| {
        let id = RelId(raw_id as u32);
        ref_counts.contains_key(&id)
            && matches!(
                node(graph, id).kind,
                RelNodeKind::Join {
                    kind: JoinKind::Filter | JoinKind::Exclude,
                    ..
                }
            )
    });
    if !has_semi_or_anti {
        return Ok(plan);
    }

    // MySQL/MariaDB compare SELECT aliases case-insensitively, so track lowercased names.
    let mut used_lower: HashSet<String> = HashSet::new();
    used_lower.insert("__empty".to_string());
    for n in &graph.nodes {
        if let Type::Record(rec) = &n.row_type {
            for k in rec.fields.keys() {
                used_lower.insert(k.to_ascii_lowercase());
            }
        }
    }
    let mut allocated_hidden: HashSet<String> = HashSet::new();
    let mut next_hidden: u32 = 0;

    for raw_id in 0..graph.nodes.len() {
        let fj_id = RelId(raw_id as u32);
        if !ref_counts.contains_key(&fj_id) {
            continue;
        }
        let RelNodeKind::Join {
            kind: JoinKind::Filter | JoinKind::Exclude,
            left,
            ..
        } = node(graph, fj_id).kind
        else {
            continue;
        };

        let mut path: Vec<RelId> = Vec::new();
        let mut suppressible_fjs: Vec<RelId> = Vec::new();
        let mut has_barrier = false;
        let mut cur = left;
        let found_sort = loop {
            if cte_names.contains_key(&cur) {
                has_barrier = true;
            }
            match &node(graph, cur).kind {
                RelNodeKind::Sort { keys, .. } => {
                    if keys.is_empty() {
                        break None;
                    }
                    break Some((cur, keys, !has_barrier));
                }
                RelNodeKind::Filter { input, .. } | RelNodeKind::Map { input, .. } => {
                    path.push(cur);
                    cur = *input;
                }
                RelNodeKind::Join {
                    kind: JoinKind::Filter | JoinKind::Exclude,
                    left: inner_left,
                    ..
                } => {
                    if !has_barrier {
                        suppressible_fjs.push(cur);
                    }
                    path.push(cur);
                    cur = *inner_left;
                }
                RelNodeKind::Limit { input, .. }
                | RelNodeKind::Offset { input, .. }
                | RelNodeKind::Distinct { input }
                | RelNodeKind::Window { input, .. } => {
                    has_barrier = true;
                    path.push(cur);
                    cur = *input;
                }
                RelNodeKind::Scan { .. }
                | RelNodeKind::Join { .. }
                | RelNodeKind::GroupBy { .. }
                | RelNodeKind::Aggregate { .. }
                | RelNodeKind::SetOp { .. } => break None,
            }
        };

        let Some((sort_id, sort_keys, suppress_sort)) = found_sort else {
            continue;
        };

        path.reverse();
        let last_distinct_idx = path
            .iter()
            .rposition(|&nid| matches!(node(graph, nid).kind, RelNodeKind::Distinct { .. }));

        let mut resolved_keys = Vec::with_capacity(sort_keys.len());
        for key in sort_keys {
            let mut cur_col = key.field.clone();
            let mut pending_needed = vec![(sort_id, cur_col.clone())];
            let mut dropped = false;
            for (i, &nid) in path.iter().enumerate() {
                let distinct_ahead = last_distinct_idx.is_some_and(|j| j > i);
                match &node(graph, nid).kind {
                    RelNodeKind::Filter { .. }
                    | RelNodeKind::Limit { .. }
                    | RelNodeKind::Offset { .. }
                    | RelNodeKind::Join { .. } => {
                        pending_needed.push((nid, cur_col.clone()));
                    }
                    RelNodeKind::Distinct { .. } => {
                        let kept = matches!(
                            &node(graph, nid).row_type,
                            Type::Record(rec) if rec.fields.contains_key(&cur_col)
                        );
                        if kept {
                            pending_needed.push((nid, cur_col.clone()));
                        } else {
                            dropped = true;
                            break;
                        }
                    }
                    RelNodeKind::Map { row, proj, .. } | RelNodeKind::Window { row, proj, .. } => {
                        let fields = expand_record(proj)?;
                        let is_passthrough = |expr: &ScalarIr| {
                            matches!(
                                &expr.kind,
                                ScalarIrKind::Col { row: r, field } if r == row && field == &cur_col
                            )
                        };
                        if fields.get(&cur_col).is_some_and(is_passthrough) {
                            pending_needed.push((nid, cur_col.clone()));
                        } else if let Some((out_name, _)) = fields
                            .iter()
                            .find(|(name, expr)| {
                                needed_cols.get(&nid).is_some_and(|s| s.contains(*name))
                                    && is_passthrough(expr)
                            })
                            .or_else(|| fields.iter().find(|(_, expr)| is_passthrough(expr)))
                        {
                            cur_col = out_name.clone();
                            pending_needed.push((nid, cur_col.clone()));
                        } else if distinct_ahead {
                            // Do not inject a hidden sort column ahead of DISTINCT, since adding
                            // a column to SELECT DISTINCT would change deduplication semantics.
                            dropped = true;
                            break;
                        } else {
                            let hidden = if let Some(existing) =
                                plan.extra_map_cols.get(&nid).and_then(|m| m.get(&cur_col))
                            {
                                existing.clone()
                            } else if allocated_hidden.contains(&cur_col) {
                                cur_col.clone()
                            } else {
                                loop {
                                    let cand = format!("__rpcql_sort_{next_hidden}");
                                    next_hidden += 1;
                                    if used_lower.insert(cand.clone()) {
                                        allocated_hidden.insert(cand.clone());
                                        break cand;
                                    }
                                }
                            };
                            plan.extra_map_cols
                                .entry(nid)
                                .or_default()
                                .insert(cur_col, hidden.clone());
                            cur_col = hidden;
                            pending_needed.push((nid, cur_col.clone()));
                        }
                    }
                    _ => unreachable!(),
                }
            }
            if dropped {
                // Stop at the first lost key so a later tie-breaker is not promoted ahead of it.
                break;
            }
            for (nid, col) in pending_needed {
                needed_cols.entry(nid).or_default().insert(col);
            }
            resolved_keys.push(SortKeyIr {
                field: cur_col,
                dir: key.dir,
                unknowns: key.unknowns,
            });
        }

        if !resolved_keys.is_empty() {
            if suppress_sort {
                plan.suppressed_sorts.insert(sort_id);
            }
            for inner_fj in suppressible_fjs {
                plan.orders.remove(&inner_fj);
            }
            plan.orders.insert(fj_id, resolved_keys);
        }
    }

    Ok(plan)
}

#[derive(Clone)]
struct WindowOver {
    full: String,
    partition_only: String,
    without_frame: String,
}

struct Emitter<'a> {
    graph: &'a RelGraph,
    param_shapes: &'a [ParamShape],
    flavor: MysqlFlavor,
    cte_names: HashMap<RelId, String>,
    emitted_ctes: HashSet<RelId>,
    needed_cols: HashMap<RelId, BTreeSet<String>>,
    filter_join_orders: HashMap<RelId, Vec<SortKeyIr>>,
    suppressed_sorts: HashSet<RelId>,
    extra_map_cols: HashMap<RelId, BTreeMap<String, String>>,
    bindings: Vec<ParamBinding>,
    next_alias: u32,
    window_over: Option<WindowOver>,
    excluded_row: Option<RowId>,
    saved_row_cols: Option<(RowId, HashMap<String, String>)>,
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

    fn emit_node_ref(
        &mut self,
        id: RelId,
        only_cols: Option<&[String]>,
    ) -> Result<String, DialectError> {
        if self.emitted_ctes.contains(&id) {
            let name = &self.cte_names[&id];
            let select = match only_cols {
                Some(cols) => select_cols_plain(cols),
                None => select_cols_plain(&self.node_cols(id)),
            };
            return Ok(format!("SELECT {select} FROM {}", quote_ident(name)));
        }
        let inner = self.emit_node_inline(id)?;
        if let Some(cols) = only_cols {
            let full = self.node_cols(id);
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
                let select =
                    self.emit_select_map_with_extras(id, &alias, &fields, &col_set, &rows)?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Join {
                kind: JoinKind::Filter | JoinKind::Exclude,
                ..
            } => self.emit_filter_join(id, id, None, None, &cols),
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
                if matches!(kind, JoinKind::Outer) {
                    return Err(DialectError(
                        "MySQL does not support FULL OUTER JOIN".to_string(),
                    ));
                }
                let l_alias = row_alias(*left_row);
                let r_alias = row_alias(*right_row);
                let l_sub = self.emit_node_ref(*left, None)?;
                let r_sub = self.emit_node_ref(*right, None)?;
                let mut rows = HashMap::new();
                rows.insert(*left_row, l_alias.clone());
                rows.insert(*right_row, r_alias.clone());

                let select = if let Some(p) = proj {
                    let fields = expand_record(p)?;
                    self.emit_select_map(&fields, &col_set, &rows)?
                } else if cols.is_empty() {
                    "1 AS `__empty`".to_string()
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
                    JoinKind::Cross => "CROSS JOIN",
                    JoinKind::Outer | JoinKind::Filter | JoinKind::Exclude => unreachable!(),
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
                let partition_only = if !partition_by.is_empty() {
                    let pb: Vec<String> = partition_by
                        .iter()
                        .map(|k| format!("{}.{}", quote_ident(&alias), quote_ident(k)))
                        .collect();
                    let clause = format!("PARTITION BY {}", pb.join(", "));
                    parts.push(clause.clone());
                    clause
                } else {
                    String::new()
                };
                if !order_by.is_empty() {
                    // MySQL requires a single ORDER BY expression when `RANGE` uses an explicit
                    // offset, so omit the `(col IS NULL)` prefix in that case. When a nullable
                    // numeric sort key requests NULL ordering opposite MySQL's default (`ASC` is
                    // NULLS FIRST, `DESC` is NULLS LAST), negate the key and flip the direction
                    // so NULLs remain at the requested end without adding a second sort key.
                    let single_range_offset = frame.is_some_and(|f| {
                        f.mode == rpcql_core::WindowFrameMode::Range && f.has_offset()
                    });
                    let input_fields = match &node(self.graph, *input).row_type {
                        Type::Record(r) => Some(&r.fields),
                        _ => None,
                    };
                    let ob: Vec<String> = order_by
                        .iter()
                        .map(|k| {
                            let col_ref = format!("{}.{}", quote_ident(&alias), quote_ident(&k.field));
                            let dir = match k.dir {
                                SortDir::Asc => "ASC",
                                SortDir::Desc => "DESC",
                            };
                            if single_range_offset {
                                let flipped_nulls = matches!(
                                    (k.dir, k.unknowns),
                                    (SortDir::Asc, UnknownsOrder::Last)
                                        | (SortDir::Desc, UnknownsOrder::First)
                                );
                                let field_ty = input_fields.and_then(|fs| fs.get(&k.field));
                                if flipped_nulls
                                    && let Some(ty) = field_ty
                                    && ty.is_maybe()
                                {
                                    let flip_dir = match k.dir {
                                        SortDir::Asc => "DESC",
                                        SortDir::Desc => "ASC",
                                    };
                                    match ty.unwrap_maybe() {
                                        Type::Scalar(sc) if sc.as_str() == "int" => {
                                            format!(
                                                "(-CAST({col_ref} AS DECIMAL(20, 0))) {flip_dir}"
                                            )
                                        }
                                        Type::Scalar(sc)
                                            if matches!(sc.as_str(), "float8" | "numeric") =>
                                        {
                                            format!("(-({col_ref})) {flip_dir}")
                                        }
                                        _ => format!("{col_ref} {dir}"),
                                    }
                                } else {
                                    format!("{col_ref} {dir}")
                                }
                            } else {
                                let null_dir = match k.unknowns {
                                    UnknownsOrder::First => "DESC",
                                    UnknownsOrder::Last => "ASC",
                                };
                                format!("({col_ref} IS NULL) {null_dir}, {col_ref} {dir}")
                            }
                        })
                        .collect();
                    parts.push(format!("ORDER BY {}", ob.join(", ")));
                }
                let without_frame = parts.join(" ");
                if let Some(f) = frame {
                    parts.push(f.to_sql());
                }
                let over = WindowOver {
                    full: parts.join(" "),
                    partition_only,
                    without_frame,
                };
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let prev_over = self.window_over.replace(over);
                let select_res =
                    self.emit_select_map_with_extras(id, &alias, &fields, &col_set, &rows);
                self.window_over = prev_over;
                let select = select_res?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Sort { input, keys } => {
                if self.suppressed_sorts.contains(&id) {
                    self.emit_node_ref(*input, None)
                } else {
                    self.emit_sort_limit_offset(id, *input, keys, None, None, &cols)
                }
            }
            RelNodeKind::Limit { input, count } => {
                self.emit_limit_offset_chain(id, *input, Some(*count), None, &cols)
            }
            RelNodeKind::Offset { input, count } => {
                self.emit_limit_offset_chain(id, *input, None, Some(*count), &cols)
            }
            RelNodeKind::Distinct { input } => {
                let alias = format!("_s{}", id.0);
                let all_cols = record_columns(&n.row_type);
                let sub = self.emit_node_ref(*input, None)?;
                let distinct_select = select_cols_qualified(&alias, &all_cols);
                let distinct_sql = format!(
                    "SELECT DISTINCT {distinct_select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                );
                if cols == all_cols {
                    Ok(distinct_sql)
                } else {
                    let outer_alias = self.fresh_alias();
                    Ok(format!(
                        "SELECT {} FROM ({distinct_sql}) AS {}",
                        select_cols_qualified(&outer_alias, &cols),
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
                let l_alias = self.fresh_alias();
                let r_alias = self.fresh_alias();
                let l_sub = self.emit_node_ref(*left, Some(req))?;
                let r_sub = self.emit_node_ref(*right, Some(req))?;
                let op = match kind {
                    SetOpKind::Union => "UNION",
                    SetOpKind::UnionAll => "UNION ALL",
                    SetOpKind::Intersect => "INTERSECT",
                    SetOpKind::Except => "EXCEPT",
                };
                Ok(format!(
                    "SELECT * FROM ({l_sub}) AS {} {op} SELECT * FROM ({r_sub}) AS {}",
                    quote_ident(&l_alias),
                    quote_ident(&r_alias)
                ))
            }
        }
    }

    /// Collapses a single-table `Scan` -> (`Filter`/`Map`/`Sort`/`Limit`/`Offset`)* chain into a
    /// flat `SELECT ... FROM base_table ...` so InnoDB applies trailing row locks (`FOR UPDATE`,
    /// `NOWAIT`, `SKIP LOCKED`, `FOR SHARE` / `LOCK IN SHARE MODE`) instead of ignoring them on a
    /// derived table. Leaves `self.bindings` untouched if the chain cannot be flattened.
    fn try_emit_flat_locked_root(&mut self, root: RelId) -> Result<Option<String>, DialectError> {
        let mut chain = Vec::new();
        let mut cur = root;
        loop {
            if self.cte_names.contains_key(&cur) {
                return Ok(None);
            }
            chain.push(cur);
            match &node(self.graph, cur).kind {
                RelNodeKind::Scan { .. } => break,
                RelNodeKind::Filter { input, .. }
                | RelNodeKind::Map { input, .. }
                | RelNodeKind::Sort { input, .. }
                | RelNodeKind::Limit { input, .. }
                | RelNodeKind::Offset { input, .. } => cur = *input,
                _ => return Ok(None),
            }
        }
        chain.reverse();

        let scan_node = node(self.graph, chain[0]);
        let RelNodeKind::Scan { table } = &scan_node.kind else {
            unreachable!();
        };
        let Type::Record(scan_rec) = &scan_node.row_type else {
            return Ok(None);
        };
        let table_name = table.clone();
        let base_row = RowId(0);
        let mut env: BTreeMap<String, ScalarIr> = scan_rec
            .fields
            .iter()
            .map(|(k, ty)| {
                (
                    k.clone(),
                    ScalarIr {
                        kind: ScalarIrKind::Col {
                            row: base_row,
                            field: k.clone(),
                        },
                        ty: ty.clone(),
                    },
                )
            })
            .collect();

        let mut where_preds: Vec<ScalarIr> = Vec::new();
        let mut order_by: Option<Vec<(ScalarIr, SortDir, UnknownsOrder)>> = None;
        let mut limit: Option<u64> = None;
        let mut offset: Option<u64> = None;

        for &nid in &chain[1..] {
            match &node(self.graph, nid).kind {
                RelNodeKind::Filter { row, pred, .. } => {
                    if limit.is_some() || offset.is_some() {
                        return Ok(None);
                    }
                    let Some(inlined) = subst_row_cols(pred, *row, &env) else {
                        return Ok(None);
                    };
                    where_preds.push(inlined);
                }
                RelNodeKind::Map { row, proj, .. } => {
                    let fields = expand_record(proj)?;
                    let mut next_env = BTreeMap::new();
                    for (name, expr) in fields {
                        let Some(inlined) = subst_row_cols(&expr, *row, &env) else {
                            return Ok(None);
                        };
                        next_env.insert(name, inlined);
                    }
                    env = next_env;
                }
                RelNodeKind::Sort { keys, .. } => {
                    if limit.is_some() || offset.is_some() || order_by.is_some() {
                        return Ok(None);
                    }
                    let mut ob = Vec::with_capacity(keys.len());
                    for k in keys {
                        let Some(expr) = env.get(&k.field) else {
                            return Ok(None);
                        };
                        ob.push((expr.clone(), k.dir, k.unknowns));
                    }
                    order_by = Some(ob);
                }
                RelNodeKind::Limit { count, .. } => {
                    limit = Some(match limit {
                        Some(prev) => prev.min(*count),
                        None => *count,
                    });
                }
                RelNodeKind::Offset { count, .. } => {
                    if limit.is_some() || offset.is_some() {
                        return Ok(None);
                    }
                    offset = Some(*count);
                }
                _ => return Ok(None),
            }
        }

        let root_cols = self.node_cols(root);
        if root_cols.iter().any(|c| !env.contains_key(c)) {
            return Ok(None);
        }

        let mut rows = HashMap::new();
        rows.insert(base_row, table_name.clone());

        let select_sql = if root_cols.is_empty() {
            "1 AS `__empty`".to_string()
        } else {
            let mut parts = Vec::with_capacity(root_cols.len());
            for col in &root_cols {
                let e = self.emit_scalar(&env[col], &rows)?;
                parts.push(format!("{e} AS {}", quote_ident(col)));
            }
            parts.join(", ")
        };

        let mut out = format!("SELECT {select_sql} FROM {}", quote_ident(&table_name));
        if !where_preds.is_empty() {
            let mut pred_parts = Vec::with_capacity(where_preds.len());
            for pred in &where_preds {
                let p = self.emit_scalar(pred, &rows)?;
                pred_parts.push(format!("({p})"));
            }
            let _ = write!(out, " WHERE {}", pred_parts.join(" AND "));
        }
        if let Some(keys) = &order_by
            && !keys.is_empty()
        {
            let mut ob_parts = Vec::with_capacity(keys.len());
            for (expr, dir, unknowns) in keys {
                let dir_sql = match dir {
                    SortDir::Asc => "ASC",
                    SortDir::Desc => "DESC",
                };
                let e1 = self.emit_scalar(expr, &rows)?;
                if expr.ty.is_maybe() {
                    let e2 = self.emit_scalar(expr, &rows)?;
                    let null_dir = match unknowns {
                        UnknownsOrder::First => "DESC",
                        UnknownsOrder::Last => "ASC",
                    };
                    ob_parts.push(format!("({e1} IS NULL) {null_dir}, {e2} {dir_sql}"));
                } else {
                    ob_parts.push(format!("{e1} {dir_sql}"));
                }
            }
            let _ = write!(out, " ORDER BY {}", ob_parts.join(", "));
        }
        match (limit, offset) {
            (Some(l), Some(o)) => {
                let _ = write!(out, " LIMIT {l} OFFSET {o}");
            }
            (Some(l), None) => {
                let _ = write!(out, " LIMIT {l}");
            }
            (None, Some(o)) => {
                let _ = write!(out, " LIMIT 18446744073709551615 OFFSET {o}");
            }
            (None, None) => {}
        }
        Ok(Some(out))
    }

    fn emit_limit_offset_chain(
        &mut self,
        id: RelId,
        mut input: RelId,
        limit: Option<u64>,
        mut offset: Option<u64>,
        cols: &[String],
    ) -> Result<String, DialectError> {
        // MySQL/MariaDB drop `ORDER BY` inside a derived table that has no `LIMIT`, so fuse
        // adjacent `Limit` / `Offset` with `Sort` or an ordered `filter_join` / `exclude_join`
        // into a single `SELECT ... ORDER BY ... LIMIT ... OFFSET ...`.
        if offset.is_none()
            && !self.emitted_ctes.contains(&input)
            && let RelNodeKind::Offset {
                input: inner,
                count,
            } = node(self.graph, input).kind
        {
            offset = Some(count);
            input = inner;
        }
        if !self.emitted_ctes.contains(&input) {
            match &node(self.graph, input).kind {
                RelNodeKind::Sort {
                    input: inner,
                    keys,
                } => {
                    let keys_cloned = keys.clone();
                    let inner_id = *inner;
                    return self.emit_sort_limit_offset(
                        id,
                        inner_id,
                        &keys_cloned,
                        limit,
                        offset,
                        cols,
                    );
                }
                RelNodeKind::Join {
                    kind: JoinKind::Filter | JoinKind::Exclude,
                    ..
                } if self.filter_join_orders.contains_key(&input) => {
                    return self.emit_filter_join(id, input, limit, offset, cols);
                }
                _ => {}
            }
        }
        let alias = format!("_s{}", id.0);
        let sub = self.emit_node_ref(input, Some(cols))?;
        let mut out = format!("SELECT * FROM ({sub}) AS {}", quote_ident(&alias));
        append_limit_offset(&mut out, limit, offset, id != self.graph.root);
        Ok(out)
    }

    fn emit_filter_join(
        &mut self,
        out_id: RelId,
        join_id: RelId,
        limit: Option<u64>,
        offset: Option<u64>,
        cols: &[String],
    ) -> Result<String, DialectError> {
        let RelNodeKind::Join {
            kind,
            left,
            right,
            left_row,
            right_row,
            pred,
            ..
        } = &node(self.graph, join_id).kind
        else {
            unreachable!();
        };
        let l_alias = row_alias(*left_row);
        let r_alias = row_alias(*right_row);
        let l_sub = self.emit_node_ref(*left, None)?;
        let r_sub = self.emit_node_ref(*right, None)?;
        let mut rows = HashMap::new();
        rows.insert(*left_row, l_alias.clone());
        rows.insert(*right_row, r_alias.clone());
        let select = select_cols_qualified(&l_alias, cols);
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
        if let Some(keys) = self.filter_join_orders.get(&join_id) {
            let _ = write!(out, " ORDER BY {}", format_order_by(&l_alias, keys));
            append_limit_offset(&mut out, limit, offset, out_id != self.graph.root);
        }
        Ok(out)
    }

    fn emit_sort_limit_offset(
        &mut self,
        id: RelId,
        input: RelId,
        keys: &[SortKeyIr],
        limit: Option<u64>,
        offset: Option<u64>,
        cols: &[String],
    ) -> Result<String, DialectError> {
        let alias = format!("_s{}", id.0);
        let sub = self.emit_node_ref(input, None)?;
        let select = select_cols_qualified(&alias, cols);
        let mut out = format!(
            "SELECT {select} FROM ({sub}) AS {} ORDER BY {}",
            quote_ident(&alias),
            format_order_by(&alias, keys)
        );
        append_limit_offset(&mut out, limit, offset, id != self.graph.root);
        Ok(out)
    }

    fn emit_select_map_inner(
        &mut self,
        extra: Option<(RelId, &str)>,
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
        if let Some((node_id, alias)) = extra
            && let Some(extras) = self.extra_map_cols.get(&node_id)
        {
            for (src, hidden) in extras {
                parts.push(format!(
                    "{}.{} AS {}",
                    quote_ident(alias),
                    quote_ident(src),
                    quote_ident(hidden)
                ));
            }
        }
        if parts.is_empty() {
            return Ok("1 AS `__empty`".to_string());
        }
        Ok(parts.join(", "))
    }

    fn emit_select_map_with_extras(
        &mut self,
        node_id: RelId,
        alias: &str,
        fields: &BTreeMap<String, ScalarIr>,
        keep: &HashSet<&str>,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        self.emit_select_map_inner(Some((node_id, alias)), fields, keep, rows)
    }

    fn emit_select_map(
        &mut self,
        fields: &BTreeMap<String, ScalarIr>,
        keep: &HashSet<&str>,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        self.emit_select_map_inner(None, fields, keep, rows)
    }

    fn push_param(&mut self, binding: ParamBinding) -> String {
        let idx = self.bindings.len();
        self.bindings.push(binding);
        format!("\0?{idx}\0")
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
                    if !f.is_finite() {
                        return Err(DialectError(format!(
                            "MySQL does not support non-finite float literal `{f}`"
                        )));
                    }
                    format!("{f:?}")
                }
                Literal::String(st) => {
                    format!(
                        "'{}'",
                        st.replace('\\', "\\\\")
                            .replace('\'', "''")
                            .replace('\0', "\\0")
                    )
                }
                Literal::Bool(true) => "TRUE".to_string(),
                Literal::Bool(false) => "FALSE".to_string(),
                Literal::Unknown | Literal::Unit => "NULL".to_string(),
            }),
            ScalarIrKind::Col { row, field } => {
                if self.excluded_row == Some(*row) {
                    return Ok(format!("VALUES({})", quote_ident(field)));
                }
                if let Some((saved_row, saved_map)) = &self.saved_row_cols
                    && saved_row == row
                    && let Some(expr) = saved_map.get(&field.to_ascii_lowercase())
                {
                    return Ok(expr.clone());
                }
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
                    BinOp::Div => {
                        if s.ty.unwrap_maybe().is_int() {
                            format!("({l} DIV {r})")
                        } else {
                            format!("({l} / {r})")
                        }
                    }
                    BinOp::Mod => format!("({l} % {r})"),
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
                        return Ok(match expr.ty.unwrap_maybe() {
                            Type::Scalar(sc) if matches!(sc.as_str(), "text" | "blob") => format!(
                                "(CASE CAST(TRIM(({e})) AS BINARY) WHEN CAST('true' AS BINARY) THEN TRUE WHEN CAST('1' AS BINARY) THEN TRUE WHEN CAST('false' AS BINARY) THEN FALSE WHEN CAST('0' AS BINARY) THEN FALSE END)"
                            ),
                            Type::Scalar(sc)
                                if matches!(sc.as_str(), "bool" | "int" | "float8" | "numeric") =>
                            {
                                format!("(({e}) <> 0)")
                            }
                            _ => format!("(CAST(({e}) AS SIGNED) <> 0)"),
                        });
                    }
                    "json" if self.flavor == MysqlFlavor::Mariadb => {
                        return Ok(if expr.ty.unwrap_maybe().is_bool() {
                            format!("(CASE (({e}) <> 0) WHEN 1 THEN 'true' WHEN 0 THEN 'false' END)")
                        } else {
                            format!("CAST(({e}) AS CHAR)")
                        });
                    }
                    _ => {}
                }
                let sql_ty = match target.as_str() {
                    "int" => "SIGNED",
                    "float8" => "DOUBLE",
                    "numeric" => "DECIMAL(38, 10)",
                    "text" => "CHAR",
                    "blob" => "BINARY",
                    "datetime" | "timestamp" => "DATETIME",
                    "date" => "DATE",
                    "time" => "TIME",
                    "json" => "JSON",
                    other => {
                        return Err(DialectError(format!(
                            "cannot lower MySQL CAST to `{other}`"
                        )));
                    }
                };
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
                if name.contains('\0') {
                    return Err(DialectError(
                        "MySQL function name cannot contain NUL byte".to_string(),
                    ));
                }
                let parts = args
                    .iter()
                    .map(|a| self.emit_scalar(a, rows))
                    .collect::<Result<Vec<_>, _>>()?;
                if name == "like" && parts.len() == 2 {
                    Ok(format!("(({}) LIKE ({}))", parts[0], parts[1]))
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
                        if name.contains('\0') {
                            return Err(DialectError(
                                "MySQL aggregate name cannot contain NUL byte".to_string(),
                            ));
                        }
                        if let Some(a) = arg {
                            format!("{name}({})", self.emit_scalar(a, rows)?)
                        } else {
                            format!("{name}()")
                        }
                    }
                };
                if let Some(over) = &self.window_over {
                    Ok(format!("{call} OVER ({})", over.full))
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
                let res = if self.flavor == MysqlFlavor::Mariadb
                    && matches!(kind, WindowFnKind::Lag | WindowFnKind::Lead)
                    && args.len() == 3
                {
                    (|| -> Result<String, DialectError> {
                        let off1 = self.emit_scalar(&args[1], rows)?;
                        let def = self.emit_scalar(&args[2], rows)?;
                        let val = self.emit_scalar(&args[0], rows)?;
                        let off2 = self.emit_scalar(&args[1], rows)?;
                        if matches!(kind, WindowFnKind::Lag) {
                            Ok(format!(
                                "(CASE WHEN ROW_NUMBER() OVER ({}) <= ({off1}) THEN ({def}) ELSE LAG({val}, {off2}) OVER ({}) END)",
                                over.without_frame, over.without_frame
                            ))
                        } else {
                            Ok(format!(
                                "(CASE WHEN (COUNT(*) OVER ({}) - ROW_NUMBER() OVER ({})) < ({off1}) THEN ({def}) ELSE LEAD({val}, {off2}) OVER ({}) END)",
                                over.partition_only, over.without_frame, over.without_frame
                            ))
                        }
                    })()
                } else {
                    args.iter()
                        .map(|a| self.emit_scalar(a, rows))
                        .collect::<Result<Vec<_>, _>>()
                        .map(|parts| {
                            format!(
                                "{}({}) OVER ({})",
                                kind.sql_name(),
                                parts.join(", "),
                                over.full
                            )
                        })
                };
                self.window_over = prev;
                res
            }
            other => Err(DialectError(format!(
                "unsupported ScalarIr node in scalar SQL context: {other:?}"
            ))),
        }
    }
}

/// Emits `SET` assignments with simultaneous semantics on MySQL/MariaDB, which normally evaluate
/// assignments left-to-right. When a column assigned at index `i` is read from `target_row` in any
/// later assignment, its pre-update value is captured into a session user variable before writing
/// and substituted into later reads. Assignments without read-after-write dependencies are emitted
/// verbatim.
fn emit_assignments(
    emitter: &mut Emitter<'_>,
    table: &str,
    row_type: &rpcql_core::RecordType,
    target_row: RowId,
    assignments: &[(String, ScalarIr)],
    rows: &HashMap<RowId, String>,
    qualify_lhs: bool,
) -> Result<Vec<String>, DialectError> {
    let table_sql = quote_ident(table);
    let mut needs_save = vec![false; assignments.len()];
    let mut seen_saved = HashSet::new();
    for i in 0..assignments.len() {
        let col = &assignments[i].0;
        let col_lower = col.to_ascii_lowercase();
        if seen_saved.contains(&col_lower) {
            continue;
        }
        if assignments[i + 1..]
            .iter()
            .any(|(_, rhs)| col_read_in_scalar(rhs, target_row, col))
        {
            needs_save[i] = true;
            seen_saved.insert(col_lower);
        }
    }

    let prev_saved = emitter.saved_row_cols.replace((target_row, HashMap::new()));
    let mut save_idx = 0usize;
    let mut set_parts = Vec::with_capacity(assignments.len());
    let mut res = Ok(());
    for (i, (col, expr)) in assignments.iter().enumerate() {
        let rhs = match emitter.emit_scalar(expr, rows) {
            Ok(s) => s,
            Err(e) => {
                res = Err(e);
                break;
            }
        };
        let rhs_sql = if needs_save[i] {
            let var_name = format!("@_rpcql_{save_idx}");
            save_idx += 1;
            let col_ref = format!("{table_sql}.{}", quote_ident(col));
            let is_json = row_type.fields.iter().any(|(k, t)| {
                k.eq_ignore_ascii_case(col)
                    && matches!(t.unwrap_maybe(), Type::Scalar(sc) if sc.as_str() == "json")
            });
            let read_expr = if emitter.flavor == MysqlFlavor::Mysql && is_json {
                format!("CAST({var_name} AS JSON)")
            } else {
                var_name.clone()
            };
            if let Some((_, map)) = emitter.saved_row_cols.as_mut() {
                map.insert(col.to_ascii_lowercase(), read_expr);
            }
            // Use `LENGTH(...)` against 2^32 (above LONGBLOB/LONGTEXT max length) so the
            // assignment always runs regardless of `NOT NULL` metadata, and `rhs` is only
            // emitted once (preserving `?` placeholder counts).
            format!(
                "IF(COALESCE(LENGTH({var_name} := {col_ref}), 0) = 4294967296, NULL, {rhs})"
            )
        } else {
            rhs
        };
        let lhs = if qualify_lhs {
            format!("{table_sql}.{}", quote_ident(col))
        } else {
            quote_ident(col)
        };
        set_parts.push(format!("{lhs} = {rhs_sql}"));
    }
    emitter.saved_row_cols = prev_saved;
    res?;
    Ok(set_parts)
}

fn col_read_in_scalar(s: &ScalarIr, target_row: RowId, col: &str) -> bool {
    match &s.kind {
        ScalarIrKind::Col { row, field } => {
            *row == target_row && field.eq_ignore_ascii_case(col)
        }
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
        | ScalarIrKind::InCapture { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => col_read_in_scalar(expr, target_row, col),
        ScalarIrKind::Binary { left, right, .. } => {
            col_read_in_scalar(left, target_row, col)
                || col_read_in_scalar(right, target_row, col)
        }
        ScalarIrKind::InList { expr, items } => {
            col_read_in_scalar(expr, target_row, col)
                || items.iter().any(|it| col_read_in_scalar(it, target_row, col))
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            col_read_in_scalar(cond, target_row, col)
                || col_read_in_scalar(then_expr, target_row, col)
                || col_read_in_scalar(else_expr, target_row, col)
        }
        ScalarIrKind::HostCall { args, .. }
        | ScalarIrKind::CallbackCall { args, .. }
        | ScalarIrKind::WindowCall { args, .. }
        | ScalarIrKind::Tuple(args) => {
            args.iter().any(|a| col_read_in_scalar(a, target_row, col))
        }
        ScalarIrKind::TupleIndex { expr, .. } | ScalarIrKind::Field { expr, .. } => {
            col_read_in_scalar(expr, target_row, col)
        }
        ScalarIrKind::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| col_read_in_scalar(a, target_row, col)),
        ScalarIrKind::RecordLit(items) => items
            .iter()
            .any(|(_, e)| col_read_in_scalar(e, target_row, col)),
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            col_read_in_scalar(base, target_row, col)
                || assigns
                    .iter()
                    .any(|(_, e)| col_read_in_scalar(e, target_row, col))
        }
        ScalarIrKind::Literal(_)
        | ScalarIrKind::Row(_)
        | ScalarIrKind::Capture(_)
        | ScalarIrKind::Param(_) => false,
    }
}

fn subst_row_cols(
    s: &ScalarIr,
    target_row: RowId,
    env: &BTreeMap<String, ScalarIr>,
) -> Option<ScalarIr> {
    let kind = match &s.kind {
        ScalarIrKind::Col { row, field } => {
            if *row != target_row {
                return None;
            }
            return env.get(field).cloned();
        }
        ScalarIrKind::Literal(l) => ScalarIrKind::Literal(l.clone()),
        ScalarIrKind::Capture(c) => ScalarIrKind::Capture(*c),
        ScalarIrKind::Param(p) => ScalarIrKind::Param(*p),
        ScalarIrKind::Unary { op, expr } => ScalarIrKind::Unary {
            op: *op,
            expr: Box::new(subst_row_cols(expr, target_row, env)?),
        },
        ScalarIrKind::Binary { op, left, right } => ScalarIrKind::Binary {
            op: *op,
            left: Box::new(subst_row_cols(left, target_row, env)?),
            right: Box::new(subst_row_cols(right, target_row, env)?),
        },
        ScalarIrKind::InList { expr, items } => ScalarIrKind::InList {
            expr: Box::new(subst_row_cols(expr, target_row, env)?),
            items: items
                .iter()
                .map(|it| subst_row_cols(it, target_row, env))
                .collect::<Option<Vec<_>>>()?,
        },
        ScalarIrKind::InCapture { expr, capture } => ScalarIrKind::InCapture {
            expr: Box::new(subst_row_cols(expr, target_row, env)?),
            capture: *capture,
        },
        ScalarIrKind::InParam { expr, param } => ScalarIrKind::InParam {
            expr: Box::new(subst_row_cols(expr, target_row, env)?),
            param: *param,
        },
        ScalarIrKind::IsUnknown(expr) => {
            ScalarIrKind::IsUnknown(Box::new(subst_row_cols(expr, target_row, env)?))
        }
        ScalarIrKind::Cast { expr, target } => ScalarIrKind::Cast {
            expr: Box::new(subst_row_cols(expr, target_row, env)?),
            target: target.clone(),
        },
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => ScalarIrKind::If {
            cond: Box::new(subst_row_cols(cond, target_row, env)?),
            then_expr: Box::new(subst_row_cols(then_expr, target_row, env)?),
            else_expr: Box::new(subst_row_cols(else_expr, target_row, env)?),
        },
        ScalarIrKind::HostCall { name, args } => ScalarIrKind::HostCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| subst_row_cols(a, target_row, env))
                .collect::<Option<Vec<_>>>()?,
        },
        ScalarIrKind::Row(_)
        | ScalarIrKind::Agg { .. }
        | ScalarIrKind::WindowCall { .. }
        | ScalarIrKind::CallbackCall { .. }
        | ScalarIrKind::RecordLit(_)
        | ScalarIrKind::RecordUpdate { .. }
        | ScalarIrKind::Tuple(_)
        | ScalarIrKind::TupleIndex { .. }
        | ScalarIrKind::Field { .. } => return None,
    };
    Some(ScalarIr {
        kind,
        ty: s.ty.clone(),
    })
}

fn record_columns(ty: &Type) -> Vec<String> {
    match ty {
        Type::Record(r) => r.fields.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn select_cols_plain(cols: &[String]) -> String {
    if cols.is_empty() {
        "1 AS `__empty`".to_string()
    } else {
        cols.iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn select_cols_qualified(alias: &str, cols: &[String]) -> String {
    if cols.is_empty() {
        "1 AS `__empty`".to_string()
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

/// Formats `SortKeyIr` entries for MySQL/MariaDB, emulating `NULLS FIRST` / `NULLS LAST` with an
/// `IS NULL` sort prefix.
fn format_order_by(alias: &str, keys: &[SortKeyIr]) -> String {
    keys.iter()
        .map(|k| {
            let col_ref = format!("{}.{}", quote_ident(alias), quote_ident(&k.field));
            let dir = match k.dir {
                SortDir::Asc => "ASC",
                SortDir::Desc => "DESC",
            };
            let null_dir = match k.unknowns {
                UnknownsOrder::First => "DESC",
                UnknownsOrder::Last => "ASC",
            };
            format!("({col_ref} IS NULL) {null_dir}, {col_ref} {dir}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn append_limit_offset(
    out: &mut String,
    limit: Option<u64>,
    offset: Option<u64>,
    preserve_order_in_subquery: bool,
) {
    match (limit, offset) {
        (Some(l), Some(o)) => {
            let _ = write!(out, " LIMIT {l} OFFSET {o}");
        }
        (Some(l), None) => {
            let _ = write!(out, " LIMIT {l}");
        }
        (None, Some(o)) => {
            let _ = write!(out, " LIMIT 18446744073709551615 OFFSET {o}");
        }
        (None, None) => {
            // Prevent MySQL/MariaDB from dropping ORDER BY inside a derived table.
            if preserve_order_in_subquery {
                out.push_str(" LIMIT 18446744073709551615");
            }
        }
    }
}

fn row_alias(row: RowId) -> String {
    format!("_r{}", row.0)
}

pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

const PLACEHOLDER_DELIM: u8 = b'\0';

fn parse_placeholder(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if bytes.get(start) != Some(&PLACEHOLDER_DELIM) || bytes.get(start + 1) != Some(&b'?') {
        return None;
    }
    let digits_start = start + 2;
    let mut j = digits_start;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j == digits_start || bytes.get(j) != Some(&PLACEHOLDER_DELIM) {
        return None;
    }
    let digits = &bytes[digits_start..j];
    if digits.len() > 1 && digits[0] == b'0' {
        return None;
    }
    let mut idx = 0usize;
    for &d in digits {
        idx = idx.checked_mul(10)?.checked_add((d - b'0') as usize)?;
    }
    Some((idx, j + 1))
}

/// Rewrites internal indexed placeholder tokens (`\0?<idx>\0`) emitted by `Emitter::push_param`
/// into positional `?` markers in a single left-to-right pass, returning `param_bindings` in exact
/// textual order.
///
/// Duplicated tokens repeat their binding; discarded tokens are omitted. Quoted literals/identifiers
/// (`'...'`, `"..."`, `` `...` ``) and MySQL comments (`/* ... */`, `-- ...`, `# ...`) are skipped
/// verbatim so their contents can never be mistaken for placeholders. String literals emitted by
/// `Emitter` also escape `\` as `\\`, `'` as `''`, and `\0` as `\0`, so emitted literals contain
/// no raw NUL bytes and close at the same quote under both default MySQL escaping and
/// `NO_BACKSLASH_ESCAPES`.
fn finalize_sql(raw: String, bindings: &[ParamBinding]) -> Result<SqlQuery, DialectError> {
    let bytes = raw.as_bytes();
    if !bytes.contains(&PLACEHOLDER_DELIM) {
        return Ok(SqlQuery {
            sql: raw,
            param_bindings: Vec::new(),
        });
    }

    let mut sql = String::with_capacity(raw.len());
    let mut param_bindings = Vec::with_capacity(bindings.len());
    let mut copy_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if b == quote {
                        i += 1;
                        if i < bytes.len() && bytes[i] == quote {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'`' => {
                // Backslash is literal inside MySQL backticked identifiers; only `` escapes `.
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'`' {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i < bytes.len() {
                    if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len()
                && bytes[i + 1] == b'-'
                && (i + 2 == bytes.len() || bytes[i + 2] <= b' ') =>
            {
                i += 2;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if b == b'\n' {
                        break;
                    }
                }
            }
            b'#' => {
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if b == b'\n' {
                        break;
                    }
                }
            }
            PLACEHOLDER_DELIM => {
                let Some((idx, next)) = parse_placeholder(bytes, i) else {
                    return Err(DialectError(
                        "internal error: malformed SQL placeholder token".to_string(),
                    ));
                };
                let Some(&binding) = bindings.get(idx) else {
                    return Err(DialectError(format!(
                        "internal error: SQL placeholder index {idx} out of bounds (len {})",
                        bindings.len()
                    )));
                };
                sql.push_str(&raw[copy_start..i]);
                sql.push('?');
                param_bindings.push(binding);
                i = next;
                copy_start = next;
            }
            _ => {
                i += 1;
            }
        }
    }
    sql.push_str(&raw[copy_start..]);
    Ok(SqlQuery {
        sql,
        param_bindings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_reorders_duplicates_and_discards_placeholders() {
        let bindings = [
            ParamBinding::Whole(10),
            ParamBinding::ListElem { param: 20, index: 1 },
            ParamBinding::Whole(30),
        ];

        // Reordered.
        let reordered = finalize_sql("SELECT \0?2\0, \0?0\0, \0?1\0".to_string(), &bindings).unwrap();
        assert_eq!(reordered.sql, "SELECT ?, ?, ?");
        assert_eq!(reordered.param_bindings, vec![bindings[2], bindings[0], bindings[1]]);

        // Duplicated and adjacent.
        let dup = finalize_sql("\0?1\0\0?1\0 + \0?0\0".to_string(), &bindings).unwrap();
        assert_eq!(dup.sql, "?? + ?");
        assert_eq!(dup.param_bindings, vec![bindings[1], bindings[1], bindings[0]]);

        // Partially discarded.
        let partial = finalize_sql("SELECT \0?2\0".to_string(), &bindings).unwrap();
        assert_eq!(partial.sql, "SELECT ?");
        assert_eq!(partial.param_bindings, vec![bindings[2]]);

        // All discarded (fast path with no NUL delimiter).
        let none = finalize_sql("SELECT 1".to_string(), &bindings).unwrap();
        assert_eq!(none.sql, "SELECT 1");
        assert!(none.param_bindings.is_empty());

        // Multi-digit index.
        let many: Vec<ParamBinding> = (0..12).map(ParamBinding::Whole).collect();
        let multi = finalize_sql("SELECT \0?11\0, \0?2\0".to_string(), &many).unwrap();
        assert_eq!(multi.sql, "SELECT ?, ?");
        assert_eq!(
            multi.param_bindings,
            vec![ParamBinding::Whole(11), ParamBinding::Whole(2)]
        );
    }

    #[test]
    fn finalize_skips_strings_identifiers_and_comments_and_handles_utf8() {
        let bindings = [ParamBinding::Whole(1), ParamBinding::Whole(2)];
        let raw = concat!(
            "SELECT /*+ NO_MERGE(__mat_0) */ ",
            "'\0?0\0 \\' \\\\ '' \\\\'' \\0 \\é café', ",
            "\"\0?0\0 \\\" \\\\ \"\" \\é\", ",
            "`\0?0\0``\0?1\0`, ",
            "`trail\\` = \0?1\0, ",
            "/* \0?0\0 */x, ",
            "/*\0?0\0*/\0?0\0, ",
            "-- \0?0\0\n",
            "--\0?0\0\n",
            "# \0?0\0\n",
            "'literal ?' ",
            "/* unclosed"
        );
        let out = finalize_sql(raw.to_string(), &bindings).unwrap();
        assert_eq!(
            out.param_bindings,
            vec![ParamBinding::Whole(2), ParamBinding::Whole(1)]
        );
        assert!(out.sql.contains("'\0?0\0 \\' \\\\ '' \\\\'' \\0 \\é café'"));
        assert!(out.sql.contains("\"\0?0\0 \\\" \\\\ \"\" \\é\""));
        assert!(out.sql.contains("`\0?0\0``\0?1\0`"));
        assert!(out.sql.contains("`trail\\` = ?"));
        assert!(out.sql.contains("/* \0?0\0 */x"));
        assert!(out.sql.contains("/*\0?0\0*/?"));
        assert!(out.sql.contains("'literal ?'"));

        // Trailing single byte after block comment close must still be visited.
        let single_tail = finalize_sql("/*a*/\0?0\0".to_string(), &bindings).unwrap();
        assert_eq!(single_tail.sql, "/*a*/?");
        assert_eq!(single_tail.param_bindings, vec![ParamBinding::Whole(1)]);

        // Unclosed comment/quote endings do not panic or out-of-bounds slice.
        for tail in ["/*/", "/*", "'abc\\", "--", "#"] {
            let s = format!("SELECT \0?0\0 {tail}");
            let r = finalize_sql(s, &bindings).unwrap();
            assert_eq!(r.sql, format!("SELECT ? {tail}"));
            assert_eq!(r.param_bindings, vec![ParamBinding::Whole(1)]);
        }

        // Line comment followed by newline still allows subsequent placeholder.
        let after_dash = finalize_sql("SELECT --\n\0?1\0".to_string(), &bindings).unwrap();
        assert_eq!(after_dash.sql, "SELECT --\n?");
        assert_eq!(after_dash.param_bindings, vec![ParamBinding::Whole(2)]);

        // Backslash-quote edge: escaped single quote at end of string still skips marker,
        // and trailing single byte after `/*a*/` that is itself a stray NUL errors out.
        let err_tail = finalize_sql("/*a*/\0".to_string(), &bindings);
        assert!(err_tail.is_err());
    }

    #[test]
    fn finalize_rejects_malformed_or_out_of_bounds_nul_tokens() {
        let bindings = [ParamBinding::Whole(0)];
        for bad in [
            "\0",
            "\0?",
            "\0?\0",
            "\0?0",
            "\0?01\0",
            "\0?abc\0",
            "\0?1\0",
            "\0?999999999999999999999999999999\0",
            "SELECT 1 + \0?2\0",
        ] {
            let err = finalize_sql(bad.to_string(), &bindings).unwrap_err();
            assert!(
                err.0.contains("placeholder"),
                "unexpected error for {bad:?}: {}",
                err.0
            );
        }
        assert!(finalize_sql("SELECT \0?0\0".to_string(), &[]).is_err());
    }

    #[test]
    fn host_call_and_custom_agg_reject_nul_bytes() {
        let mut fields = BTreeMap::new();
        fields.insert("x".to_string(), Type::int());
        let rt = Type::Record(rpcql_core::RecordType::new(fields));
        let make_graph = |kind: ScalarIrKind| RelGraph {
            nodes: vec![
                RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan { table: "t".into() },
                    row_type: rt.clone(),
                },
                RelNode {
                    id: RelId(1),
                    kind: RelNodeKind::Map {
                        input: RelId(0),
                        row: RowId(0),
                        proj: ScalarIr {
                            kind: ScalarIrKind::RecordLit(vec![(
                                "x".to_string(),
                                ScalarIr {
                                    kind,
                                    ty: Type::int(),
                                },
                            )]),
                            ty: rt.clone(),
                        },
                    },
                    row_type: rt.clone(),
                },
            ],
            root: RelId(1),
            row_lock: None,
        };

        let hc = make_graph(ScalarIrKind::HostCall {
            name: "f\0?0\0".into(),
            args: vec![ScalarIr {
                kind: ScalarIrKind::Param(0),
                ty: Type::int(),
            }],
        });
        assert!(lower(&hc, &[ParamShape::Scalar]).unwrap_err().0.contains("NUL"));

        let agg = make_graph(ScalarIrKind::Agg {
            kind: AggKind::Custom("g\0?0\0".into()),
            arg: None,
        });
        assert!(lower(&agg, &[]).unwrap_err().0.contains("NUL"));
    }
}

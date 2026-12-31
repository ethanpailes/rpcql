use rpcql_core::{
    AggKind, BinOp, DialectError, JoinKind, Literal, ModPlan, ModPlanKind, OnConflictAction,
    OnConflictClause, ParamBinding,
    ParamShape, RelGraph, RelId, RelNode, RelNodeKind, RowId, ScalarIr, ScalarIrKind, SetOpKind,
    SortDir, SqlQuery, Type, UnOp, UnknownsOrder, compute_needed_cols, expand_record,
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
    flavor: crate::dialect::MysqlFlavor,
) -> Result<SqlQuery, DialectError> {
    let mut bindings = Vec::new();
    let mut next_alias = 0;
    let mut sql = lower_graph_sql(graph, param_shapes, &mut bindings, &mut next_alias)?;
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

    let mut emitter = Emitter {
        graph,
        param_shapes,
        cte_names,
        emitted_ctes: HashSet::new(),
        needed_cols,
        bindings: std::mem::take(bindings),
        next_alias: *next_alias,
        window_over: None,
        excluded_row: None,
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

fn graph_scans_table(graph: &RelGraph, target_table: &str) -> bool {
    let mut stack = vec![graph.root];
    let mut visited = HashSet::new();
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        match &node(graph, id).kind {
            RelNodeKind::Scan { table } => {
                if table == target_table {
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
        let sub_sql =
            lower_graph_sql(&ef.source, param_shapes, &mut bindings, &mut emitter.next_alias)?;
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
/// `Ok(None)` when a dynamically composed `update` assigns zero columns.
///
/// Rejects `.returning(...)` because MySQL does not support `INSERT/UPDATE ... RETURNING`.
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
        cte_names: HashMap::new(),
        emitted_ctes: HashSet::new(),
        needed_cols: HashMap::new(),
        bindings: Vec::new(),
        next_alias: 0,
        window_over: None,
        excluded_row: None,
    };

    let classify_on_conflict = |oc: Option<&OnConflictClause>,
                                emitter: &mut Emitter<'_>,
                                table: &str|
     -> Result<(bool, String), DialectError> {
        let Some(oc) = oc else {
            return Ok((false, String::new()));
        };
        if !oc.target.is_empty() {
            return Err(DialectError(
                "MySQL does not support column-targeted `on_conflict(:col, ...)`; omit target columns (`on_conflict(...)`) to handle any PRIMARY KEY or UNIQUE conflict".to_string(),
            ));
        }
        match &oc.action {
            OnConflictAction::DoNothing => Ok((true, String::new())),
            OnConflictAction::DoUpdate {
                existing_row,
                excluded_row,
                assignments,
            } => {
                if assignments.is_empty() {
                    return Ok((true, String::new()));
                }
                let mut rows = HashMap::new();
                rows.insert(*existing_row, table.to_string());
                emitter.excluded_row = Some(*excluded_row);
                let mut set_parts = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    let rhs = emitter.emit_scalar(expr, &rows)?;
                    set_parts.push(format!("{} = {rhs}", quote_ident(col)));
                }
                emitter.excluded_row = None;
                Ok((
                    false,
                    format!(" ON DUPLICATE KEY UPDATE {}", set_parts.join(", ")),
                ))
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
            let (ignore, suffix) =
                classify_on_conflict(on_conflict.as_ref(), &mut emitter, &plan.table)?;
            let kw = if ignore { "INSERT IGNORE INTO" } else { "INSERT INTO" };
            format!("{kw} {table_sql} {body}{suffix}")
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
            let (ignore, suffix) =
                classify_on_conflict(on_conflict.as_ref(), &mut emitter, &plan.table)?;
            let kw = if ignore { "INSERT IGNORE INTO" } else { "INSERT INTO" };
            format!(
                "{kw} {table_sql} ({}) VALUES {}{suffix}",
                cols_sql.join(", "),
                tuples_sql.join(", ")
            )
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
                .map(|c| format!("`_src`.{}", quote_ident(c)))
                .collect();
            let (ignore, suffix) =
                classify_on_conflict(on_conflict.as_ref(), &mut emitter, &plan.table)?;
            let kw = if ignore { "INSERT IGNORE INTO" } else { "INSERT INTO" };
            format!(
                "{kw} {table_sql} ({}) SELECT {} FROM ({}) AS `_src`{suffix}",
                cols_sql.join(", "),
                if select_sql.is_empty() {
                    "1".to_string()
                } else {
                    select_sql.join(", ")
                },
                sub.sql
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

                let mut set_parts = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    let rhs = emitter.emit_scalar(expr, &rows)?;
                    set_parts.push(format!("{table_sql}.{} = {rhs}", quote_ident(col)));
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
                let mut set_parts = Vec::with_capacity(assignments.len());
                for (col, expr) in assignments {
                    let rhs = emitter.emit_scalar(expr, &rows)?;
                    set_parts.push(format!("{} = {rhs}", quote_ident(col)));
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
    };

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

struct Emitter<'a> {
    graph: &'a RelGraph,
    param_shapes: &'a [ParamShape],
    cte_names: HashMap<RelId, String>,
    emitted_ctes: HashSet<RelId>,
    needed_cols: HashMap<RelId, BTreeSet<String>>,
    bindings: Vec<ParamBinding>,
    next_alias: u32,
    window_over: Option<String>,
    excluded_row: Option<RowId>,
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
                let select = self.emit_select_map(&fields, &col_set, &rows)?;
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

                if matches!(kind, JoinKind::Filter | JoinKind::Exclude) {
                    let select = if cols.is_empty() {
                        "1 AS `__empty`".to_string()
                    } else {
                        cols.iter()
                            .map(|c| {
                                format!(
                                    "{}.{} AS {}",
                                    quote_ident(&l_alias),
                                    quote_ident(c),
                                    quote_ident(c)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let kw = if matches!(kind, JoinKind::Filter) {
                        "EXISTS"
                    } else {
                        "NOT EXISTS"
                    };
                    let pred_expr = pred.as_ref().ok_or_else(|| {
                        DialectError("filter_join/exclude_join missing predicate".to_string())
                    })?;
                    let on_sql = self.emit_scalar(pred_expr, &rows)?;
                    return Ok(format!(
                        "SELECT {select} FROM ({l_sub}) AS {} WHERE {kw} (SELECT 1 FROM ({r_sub}) AS {} WHERE {on_sql})",
                        quote_ident(&l_alias),
                        quote_ident(&r_alias)
                    ));
                }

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
                if !partition_by.is_empty() {
                    let pb: Vec<String> = partition_by
                        .iter()
                        .map(|k| format!("{}.{}", quote_ident(&alias), quote_ident(k)))
                        .collect();
                    parts.push(format!("PARTITION BY {}", pb.join(", ")));
                }
                if !order_by.is_empty() {
                    // MySQL requires a single ORDER BY expression when `RANGE` uses an explicit
                    // offset, so omit the `(col IS NULL)` prefix in that case.
                    let single_range_offset = frame.is_some_and(|f| {
                        f.mode == rpcql_core::WindowFrameMode::Range && f.has_offset()
                    });
                    let ob: Vec<String> = order_by
                        .iter()
                        .map(|k| {
                            let col_ref = format!("{}.{}", quote_ident(&alias), quote_ident(&k.field));
                            let dir = match k.dir {
                                SortDir::Asc => "ASC",
                                SortDir::Desc => "DESC",
                            };
                            if single_range_offset {
                                format!("{col_ref} {dir}")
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
                if let Some(f) = frame {
                    parts.push(f.to_sql());
                }
                let mut rows = HashMap::new();
                rows.insert(*row, alias.clone());
                let fields = expand_record(proj)?;
                let prev_over = self.window_over.replace(parts.join(" "));
                let select_res = self.emit_select_map(&fields, &col_set, &rows);
                self.window_over = prev_over;
                let select = select_res?;
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
            }
            RelNodeKind::Sort { input, keys } => {
                self.emit_sort_limit_offset(id, *input, keys, None, None, &cols)
            }
            RelNodeKind::Limit { input, count } => {
                self.emit_limit_offset_chain(id, *input, Some(*count), None, &cols)
            }
            RelNodeKind::Offset { input, count } => {
                self.emit_limit_offset_chain(id, *input, None, Some(*count), &cols)
            }
            RelNodeKind::Distinct { input } => {
                let alias = format!("_s{}", id.0);
                let sub = self.emit_node_ref(*input, None)?;
                let select = select_cols_qualified(&alias, &cols);
                Ok(format!(
                    "SELECT DISTINCT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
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

    fn emit_limit_offset_chain(
        &mut self,
        id: RelId,
        mut input: RelId,
        limit: Option<u64>,
        mut offset: Option<u64>,
        cols: &[String],
    ) -> Result<String, DialectError> {
        // MySQL/MariaDB drop `ORDER BY` inside a derived table that has no `LIMIT`, so fuse
        // adjacent `Limit` / `Offset` / `Sort` nodes into a single `SELECT ... ORDER BY ... LIMIT ... OFFSET ...`.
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
        if !self.emitted_ctes.contains(&input)
            && let RelNodeKind::Sort {
                input: inner,
                keys,
            } = &node(self.graph, input).kind
        {
            let keys_cloned = keys.clone();
            let inner_id = *inner;
            return self.emit_sort_limit_offset(id, inner_id, &keys_cloned, limit, offset, cols);
        }
        let alias = format!("_s{}", id.0);
        let sub = self.emit_node_ref(input, Some(cols))?;
        let mut out = format!("SELECT * FROM ({sub}) AS {}", quote_ident(&alias));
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
                if id != self.graph.root {
                    out.push_str(" LIMIT 18446744073709551615");
                }
            }
        }
        Ok(out)
    }

    fn emit_sort_limit_offset(
        &mut self,
        id: RelId,
        input: RelId,
        keys: &[rpcql_core::SortKeyIr],
        limit: Option<u64>,
        offset: Option<u64>,
        cols: &[String],
    ) -> Result<String, DialectError> {
        let alias = format!("_s{}", id.0);
        let sub = self.emit_node_ref(input, None)?;
        let select = select_cols_qualified(&alias, cols);
        // MySQL lacks `NULLS FIRST` / `NULLS LAST`; emulate with an `IS NULL` sort prefix.
        let order: Vec<String> = keys
            .iter()
            .map(|k| {
                let col_ref = format!("{}.{}", quote_ident(&alias), quote_ident(&k.field));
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
            .collect();
        let mut out = format!(
            "SELECT {select} FROM ({sub}) AS {} ORDER BY {}",
            quote_ident(&alias),
            order.join(", ")
        );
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
                if id != self.graph.root {
                    out.push_str(" LIMIT 18446744073709551615");
                }
            }
        }
        Ok(out)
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
            return Ok("1 AS `__empty`".to_string());
        }
        Ok(parts.join(", "))
    }

    fn push_param(&mut self, binding: ParamBinding) -> String {
        self.bindings.push(binding);
        "?".to_string()
    }

    fn emit_scalar(
        &mut self,
        s: &ScalarIr,
        rows: &HashMap<RowId, String>,
    ) -> Result<String, DialectError> {
        match &s.kind {
            ScalarIrKind::Literal(lit) => Ok(match lit {
                Literal::Int(i) => i.to_string(),
                Literal::Float(f) => format!("{f:?}"),
                Literal::String(st) => {
                    format!("'{}'", st.replace('\\', "\\\\").replace('\'', "''"))
                }
                Literal::Bool(true) => "TRUE".to_string(),
                Literal::Bool(false) => "FALSE".to_string(),
                Literal::Unknown | Literal::Unit => "NULL".to_string(),
            }),
            ScalarIrKind::Col { row, field } => {
                if self.excluded_row == Some(*row) {
                    return Ok(format!("VALUES({})", quote_ident(field)));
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
                    BinOp::Div => format!("({l} / {r})"),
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
                let sql_ty = match target.as_str() {
                    "bool" | "int" => "SIGNED",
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

fn row_alias(row: RowId) -> String {
    format!("_r{}", row.0)
}

pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

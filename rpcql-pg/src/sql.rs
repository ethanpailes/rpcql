use rpcql_core::{
    AggKind, BinOp, DialectError, JoinKind, Literal, ParamBinding, ParamShape, RelGraph, RelId,
    RelNode, RelNodeKind, RowId, ScalarIr, ScalarIrKind, SetOpKind, SortDir, SqlQuery, Type, UnOp,
    UnknownsOrder,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;

/// Lowers a callback-free `RelGraph` into parameterized PostgreSQL SQL (`$1, $2, ...`).
///
/// Non-empty `in` list captures emit `((expr) = ANY($k))` with `ParamBinding::Whole(param)`;
/// empty lists emit `FALSE` (matching SQL `IN` semantics without needing an array cast).
pub fn lower(graph: &RelGraph, param_shapes: &[ParamShape]) -> Result<SqlQuery, DialectError> {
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
        bindings: Vec::new(),
        next_alias: 0,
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

    Ok(SqlQuery {
        sql,
        param_bindings: emitter.bindings,
    })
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
            RelNodeKind::Sort { input, keys } => {
                let alias = self.fresh_alias();
                let sub = self.emit_node_ref(*input, None)?;
                let select = select_cols_qualified(&alias, &cols);
                let order: Vec<String> = keys
                    .iter()
                    .map(|k| {
                        let dir = match k.dir {
                            SortDir::Asc => "ASC",
                            SortDir::Desc => "DESC",
                        };
                        let nulls = match k.unknowns {
                            UnknownsOrder::First => "NULLS FIRST",
                            UnknownsOrder::Last => "NULLS LAST",
                        };
                        format!("{}.{} {dir} {nulls}", quote_ident(&alias), quote_ident(&k.field))
                    })
                    .collect();
                Ok(format!(
                    "SELECT {select} FROM ({sub}) AS {} ORDER BY {}",
                    quote_ident(&alias),
                    order.join(", ")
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
                let alias = self.fresh_alias();
                let sub = self.emit_node_ref(*input, None)?;
                let select = select_cols_qualified(&alias, &cols);
                Ok(format!(
                    "SELECT DISTINCT {select} FROM ({sub}) AS {}",
                    quote_ident(&alias)
                ))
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
                Literal::Float(f) => format!("{f:?}"),
                Literal::String(st) => format!("'{}'", st.replace('\'', "''")),
                Literal::Bool(true) => "TRUE".to_string(),
                Literal::Bool(false) => "FALSE".to_string(),
                Literal::Unknown | Literal::Unit => "NULL".to_string(),
            }),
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
                let ph = self.push_param(ParamBinding::Whole(*param));
                Ok(format!("(({e}) = ANY({ph}))"))
            }
            ScalarIrKind::IsUnknown(expr) => {
                let e = self.emit_scalar(expr, rows)?;
                Ok(format!("(({e}) IS NULL)"))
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
            ScalarIrKind::Agg { kind, arg } => Ok(match kind {
                AggKind::CountAll => "COUNT(*)".to_string(),
                AggKind::Count => {
                    format!("COUNT({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?)
                }
                AggKind::CountDistinct => format!(
                    "COUNT(DISTINCT {})",
                    self.emit_scalar(arg.as_ref().unwrap(), rows)?
                ),
                AggKind::Sum => format!("SUM({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?),
                AggKind::Avg => format!("AVG({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?),
                AggKind::Min => format!("MIN({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?),
                AggKind::Max => format!("MAX({})", self.emit_scalar(arg.as_ref().unwrap(), rows)?),
                AggKind::Custom(name) => {
                    if let Some(a) = arg {
                        format!("{name}({})", self.emit_scalar(a, rows)?)
                    } else {
                        format!("{name}()")
                    }
                }
            }),
            other => Err(DialectError(format!(
                "unsupported ScalarIr node in scalar SQL context: {other:?}"
            ))),
        }
    }
}

fn expand_record(s: &ScalarIr) -> Result<BTreeMap<String, ScalarIr>, DialectError> {
    match &s.kind {
        ScalarIrKind::RecordLit(items) => {
            Ok(items.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
        ScalarIrKind::Row(rid) => {
            let Type::Record(rec) = &s.ty else {
                return Err(DialectError("expected record type on Row".to_string()));
            };
            Ok(rec
                .fields
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        ScalarIr {
                            kind: ScalarIrKind::Col {
                                row: *rid,
                                field: k.clone(),
                            },
                            ty: v.clone(),
                        },
                    )
                })
                .collect())
        }
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => {
            let base_map = expand_record(base)?;
            let removed: HashSet<&str> = removes.iter().map(String::as_str).collect();
            let renamed_from: HashSet<&str> = renames.iter().map(|(f, _)| f.as_str()).collect();
            let assigned: HashSet<&str> = assigns.iter().map(|(k, _)| k.as_str()).collect();

            let mut out = BTreeMap::new();
            for (k, v) in &base_map {
                if !removed.contains(k.as_str())
                    && !renamed_from.contains(k.as_str())
                    && !assigned.contains(k.as_str())
                {
                    out.insert(k.clone(), v.clone());
                }
            }
            for (from, to) in renames {
                if let Some(v) = base_map.get(from) {
                    out.insert(to.clone(), v.clone());
                }
            }
            for (k, v) in assigns {
                out.insert(k.clone(), v.clone());
            }
            Ok(out)
        }
        other => Err(DialectError(format!(
            "expected record expression in projection, found {other:?}"
        ))),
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

/// Computes the minimal set of columns required from each `RelNode` so unreferenced columns
/// are pruned from `Scan` and intermediate subqueries (and dropping an unread column on a live
/// table does not break SQL execution).
fn compute_needed_cols(graph: &RelGraph) -> Result<HashMap<RelId, BTreeSet<String>>, DialectError> {
    let mut needed: HashMap<RelId, BTreeSet<String>> = HashMap::new();
    let root_cols: BTreeSet<String> = record_columns(&node(graph, graph.root).row_type)
        .into_iter()
        .collect();
    needed.insert(graph.root, root_cols);

    for raw_id in (0..graph.nodes.len()).rev() {
        let id = RelId(raw_id as u32);
        let Some(out) = needed.get(&id).cloned() else {
            continue;
        };
        let n = node(graph, id);
        match &n.kind {
            RelNodeKind::Scan { .. } => {}
            RelNodeKind::Filter { input, row, pred } => {
                let req = needed.entry(*input).or_default();
                req.extend(out);
                collect_scalar_cols(pred, *row, req);
            }
            RelNodeKind::Sort { input, keys } => {
                let req = needed.entry(*input).or_default();
                req.extend(out);
                for k in keys {
                    req.insert(k.field.clone());
                }
            }
            RelNodeKind::Limit { input, .. } | RelNodeKind::Offset { input, .. } => {
                needed.entry(*input).or_default().extend(out);
            }
            RelNodeKind::Distinct { input } => {
                let all = record_columns(&node(graph, *input).row_type);
                needed.entry(*input).or_default().extend(all);
            }
            RelNodeKind::Map { input, row, proj } => {
                let fields = expand_record(proj)?;
                let req = needed.entry(*input).or_default();
                for (k, expr) in &fields {
                    if out.contains(k) {
                        collect_scalar_cols(expr, *row, req);
                    }
                }
            }
            RelNodeKind::GroupBy {
                input,
                row,
                keys,
                proj,
            } => {
                let fields = expand_record(proj)?;
                let req = needed.entry(*input).or_default();
                req.extend(keys.iter().cloned());
                for (k, expr) in &fields {
                    if out.contains(k) {
                        collect_scalar_cols(expr, *row, req);
                    }
                }
            }
            RelNodeKind::Aggregate { input, row, proj } => {
                let fields = expand_record(proj)?;
                let req = needed.entry(*input).or_default();
                for (k, expr) in &fields {
                    if out.contains(k) {
                        collect_scalar_cols(expr, *row, req);
                    }
                }
            }
            RelNodeKind::Join {
                left,
                right,
                left_row,
                right_row,
                pred,
                proj,
                merged_keys,
                ..
            } => {
                let mut l_req = BTreeSet::new();
                let mut r_req = BTreeSet::new();
                if let Some(p) = pred {
                    collect_scalar_cols(p, *left_row, &mut l_req);
                    collect_scalar_cols(p, *right_row, &mut r_req);
                }
                if let Some(p) = proj {
                    let fields = expand_record(p)?;
                    for (k, expr) in &fields {
                        if out.contains(k) {
                            collect_scalar_cols(expr, *left_row, &mut l_req);
                            collect_scalar_cols(expr, *right_row, &mut r_req);
                        }
                    }
                } else {
                    let merged_set: HashSet<&str> =
                        merged_keys.iter().map(|(k, _)| k.as_str()).collect();
                    let l_cols: HashSet<String> =
                        record_columns(&node(graph, *left).row_type)
                            .into_iter()
                            .collect();
                    for c in &out {
                        if merged_set.contains(c.as_str()) {
                            l_req.insert(c.clone());
                            r_req.insert(c.clone());
                        } else if l_cols.contains(c) {
                            l_req.insert(c.clone());
                        } else {
                            r_req.insert(c.clone());
                        }
                    }
                }
                needed.entry(*left).or_default().extend(l_req);
                needed.entry(*right).or_default().extend(r_req);
            }
            RelNodeKind::SetOp { kind, left, right } => {
                if matches!(kind, SetOpKind::UnionAll) {
                    needed.entry(*left).or_default().extend(out.iter().cloned());
                    needed.entry(*right).or_default().extend(out);
                } else {
                    let all = record_columns(&n.row_type);
                    needed.entry(*left).or_default().extend(all.iter().cloned());
                    needed.entry(*right).or_default().extend(all);
                }
            }
        }
    }
    Ok(needed)
}

fn collect_scalar_cols(s: &ScalarIr, target_row: RowId, out: &mut BTreeSet<String>) {
    match &s.kind {
        ScalarIrKind::Col { row, field } if *row == target_row => {
            out.insert(field.clone());
        }
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::InCapture { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => collect_scalar_cols(expr, target_row, out),
        ScalarIrKind::Binary { left, right, .. } => {
            collect_scalar_cols(left, target_row, out);
            collect_scalar_cols(right, target_row, out);
        }
        ScalarIrKind::InList { expr, items } => {
            collect_scalar_cols(expr, target_row, out);
            for it in items {
                collect_scalar_cols(it, target_row, out);
            }
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_scalar_cols(cond, target_row, out);
            collect_scalar_cols(then_expr, target_row, out);
            collect_scalar_cols(else_expr, target_row, out);
        }
        ScalarIrKind::HostCall { args, .. } | ScalarIrKind::CallbackCall { args, .. } => {
            for a in args {
                collect_scalar_cols(a, target_row, out);
            }
        }
        ScalarIrKind::Agg { arg: Some(a), .. } => collect_scalar_cols(a, target_row, out),
        ScalarIrKind::RecordLit(items) => {
            for (_, e) in items {
                collect_scalar_cols(e, target_row, out);
            }
        }
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            collect_scalar_cols(base, target_row, out);
            for (_, e) in assigns {
                collect_scalar_cols(e, target_row, out);
            }
        }
        ScalarIrKind::Col { .. }
        | ScalarIrKind::Row(_)
        | ScalarIrKind::Literal(_)
        | ScalarIrKind::Capture(_)
        | ScalarIrKind::Param(_)
        | ScalarIrKind::Agg { arg: None, .. } => {}
    }
}

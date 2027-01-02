use crate::dialect::DialectError;
use crate::ir::{RelGraph, RelNode, RelNodeKind, ScalarIr, ScalarIrKind};
use crate::ops::SetOpKind;
use crate::types::{RelId, RowId, Type};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Expands a record-producing `ScalarIr` (`RecordLit`, `Row`, or `RecordUpdate`) into its
/// flat column-name-to-expression map.
pub fn expand_record(s: &ScalarIr) -> Result<BTreeMap<String, ScalarIr>, DialectError> {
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

/// Computes the minimal set of columns required from each `RelNode` in `graph` so backends
/// can prune unreferenced columns from `Scan` and intermediate subqueries.
pub fn compute_needed_cols(
    graph: &RelGraph,
) -> Result<HashMap<RelId, BTreeSet<String>>, DialectError> {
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
            RelNodeKind::Window {
                input,
                row,
                partition_by,
                order_by,
                proj,
                ..
            } => {
                let fields = expand_record(proj)?;
                let req = needed.entry(*input).or_default();
                req.extend(partition_by.iter().cloned());
                for sk in order_by {
                    req.insert(sk.field.clone());
                }
                for (k, expr) in &fields {
                    if out.contains(k) {
                        collect_scalar_cols(expr, *row, req);
                    }
                }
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
                let mut l_req = BTreeSet::new();
                let mut r_req = BTreeSet::new();
                if let Some(p) = pred {
                    collect_scalar_cols(p, *left_row, &mut l_req);
                    collect_scalar_cols(p, *right_row, &mut r_req);
                }
                if matches!(kind, crate::JoinKind::Filter | crate::JoinKind::Exclude) {
                    l_req.extend(out);
                } else if let Some(p) = proj {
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
                    let l_cols: HashSet<String> = record_columns(&node(graph, *left).row_type)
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

fn node(graph: &RelGraph, id: RelId) -> &RelNode {
    &graph.nodes[id.0 as usize]
}

fn record_columns(ty: &Type) -> Vec<String> {
    match ty {
        Type::Record(r) => r.fields.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

fn collect_scalar_cols(s: &ScalarIr, target_row: RowId, out: &mut BTreeSet<String>) {
    match &s.kind {
        ScalarIrKind::Col { row, field } if *row == target_row => {
            out.insert(field.clone());
        }
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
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
        ScalarIrKind::HostCall { args, .. }
        | ScalarIrKind::CallbackCall { args, .. }
        | ScalarIrKind::WindowCall { args, .. }
        | ScalarIrKind::Tuple(args) => {
            for a in args {
                collect_scalar_cols(a, target_row, out);
            }
        }
        ScalarIrKind::TupleIndex { expr, .. } | ScalarIrKind::Field { expr, .. } => {
            collect_scalar_cols(expr, target_row, out);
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

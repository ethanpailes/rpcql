use crate::error::RuntimeError;
use crate::value::CallbackValue;
use rpcql_core::{QueryParamIr, RowId, ScalarIr, ScalarIrKind};
use std::collections::HashMap;

pub struct AstBudget {
    pub used: usize,
    pub max: usize,
}

impl AstBudget {
    pub fn charge(&mut self, n: usize) -> Result<(), RuntimeError> {
        self.used = self.used.saturating_add(n);
        if self.used > self.max {
            Err(RuntimeError::AstNodeBudgetExceeded(self.max))
        } else {
            Ok(())
        }
    }

    pub fn count_scalar(&mut self, s: &ScalarIr) -> Result<(), RuntimeError> {
        self.charge(1)?;
        match &s.kind {
            ScalarIrKind::Literal(_)
            | ScalarIrKind::Col { .. }
            | ScalarIrKind::Row(_)
            | ScalarIrKind::Capture(_)
            | ScalarIrKind::Param(_) => Ok(()),
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. }
            | ScalarIrKind::InCapture { expr, .. }
            | ScalarIrKind::InParam { expr, .. } => self.count_scalar(expr),
            ScalarIrKind::Binary { left, right, .. } => {
                self.count_scalar(left)?;
                self.count_scalar(right)
            }
            ScalarIrKind::InList { expr, items } => {
                self.count_scalar(expr)?;
                for it in items {
                    self.count_scalar(it)?;
                }
                Ok(())
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.count_scalar(cond)?;
                self.count_scalar(then_expr)?;
                self.count_scalar(else_expr)
            }
            ScalarIrKind::HostCall { args, .. }
            | ScalarIrKind::CallbackCall { args, .. }
            | ScalarIrKind::WindowCall { args, .. } => {
                for a in args {
                    self.count_scalar(a)?;
                }
                Ok(())
            }
            ScalarIrKind::Agg { arg: Some(a), .. } => self.count_scalar(a),
            ScalarIrKind::Agg { arg: None, .. } => Ok(()),
            ScalarIrKind::RecordLit(fs) => {
                for (_, e) in fs {
                    self.count_scalar(e)?;
                }
                Ok(())
            }
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                self.count_scalar(base)?;
                for (_, e) in assigns {
                    self.count_scalar(e)?;
                }
                Ok(())
            }
        }
    }
}

/// Beta-reduces `cb(args)` using capture-avoiding (call-by-name) AST substitution.
pub fn inline_callback(
    cb: &CallbackValue,
    args: Vec<ScalarIr>,
    budget: &mut AstBudget,
) -> Result<ScalarIr, RuntimeError> {
    let mut subst = HashMap::new();
    match &cb.param {
        QueryParamIr::Wildcard => {}
        QueryParamIr::Row(rid) => {
            if let Some(arg) = args.into_iter().next() {
                subst.insert(*rid, arg);
            }
        }
        QueryParamIr::Tuple(rids) => {
            if rids.len() != args.len() {
                return Err(RuntimeError::InternalTypeError(format!(
                    "callback expected {} argument(s), found {}",
                    rids.len(),
                    args.len()
                )));
            }
            for (rid, arg) in rids.iter().zip(args.into_iter()) {
                subst.insert(*rid, arg);
            }
        }
    }
    subst_scalar(&cb.body, &subst, budget)
}

/// Substitutes `RowId -> ScalarIr` throughout `s`, enforcing `budget`.
pub fn subst_scalar(
    s: &ScalarIr,
    subst: &HashMap<RowId, ScalarIr>,
    budget: &mut AstBudget,
) -> Result<ScalarIr, RuntimeError> {
    budget.charge(1)?;
    let kind = match &s.kind {
        ScalarIrKind::Literal(l) => ScalarIrKind::Literal(l.clone()),
        ScalarIrKind::Param(i) => ScalarIrKind::Param(*i),
        ScalarIrKind::Capture(i) => ScalarIrKind::Capture(*i),
        ScalarIrKind::Row(rid) => {
            if let Some(repl) = subst.get(rid) {
                budget.count_scalar(repl)?;
                return Ok(repl.clone());
            }
            ScalarIrKind::Row(*rid)
        }
        ScalarIrKind::Col { row, field } => {
            if let Some(repl) = subst.get(row) {
                return project_field(repl, field, &s.ty, budget);
            }
            ScalarIrKind::Col {
                row: *row,
                field: field.clone(),
            }
        }
        ScalarIrKind::Unary { op, expr } => ScalarIrKind::Unary {
            op: *op,
            expr: Box::new(subst_scalar(expr, subst, budget)?),
        },
        ScalarIrKind::Binary { op, left, right } => ScalarIrKind::Binary {
            op: *op,
            left: Box::new(subst_scalar(left, subst, budget)?),
            right: Box::new(subst_scalar(right, subst, budget)?),
        },
        ScalarIrKind::InList { expr, items } => ScalarIrKind::InList {
            expr: Box::new(subst_scalar(expr, subst, budget)?),
            items: items
                .iter()
                .map(|it| subst_scalar(it, subst, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::InCapture { expr, capture } => ScalarIrKind::InCapture {
            expr: Box::new(subst_scalar(expr, subst, budget)?),
            capture: *capture,
        },
        ScalarIrKind::InParam { expr, param } => ScalarIrKind::InParam {
            expr: Box::new(subst_scalar(expr, subst, budget)?),
            param: *param,
        },
        ScalarIrKind::IsUnknown(expr) => {
            ScalarIrKind::IsUnknown(Box::new(subst_scalar(expr, subst, budget)?))
        }
        ScalarIrKind::Cast { expr, target } => ScalarIrKind::Cast {
            expr: Box::new(subst_scalar(expr, subst, budget)?),
            target: target.clone(),
        },
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => ScalarIrKind::If {
            cond: Box::new(subst_scalar(cond, subst, budget)?),
            then_expr: Box::new(subst_scalar(then_expr, subst, budget)?),
            else_expr: Box::new(subst_scalar(else_expr, subst, budget)?),
        },
        ScalarIrKind::HostCall { name, args } => ScalarIrKind::HostCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| subst_scalar(a, subst, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::WindowCall { kind, args } => ScalarIrKind::WindowCall {
            kind: *kind,
            args: args
                .iter()
                .map(|a| subst_scalar(a, subst, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::Agg { kind, arg } => ScalarIrKind::Agg {
            kind: kind.clone(),
            arg: arg
                .as_ref()
                .map(|a| subst_scalar(a, subst, budget).map(Box::new))
                .transpose()?,
        },
        ScalarIrKind::CallbackCall { capture, args } => ScalarIrKind::CallbackCall {
            capture: *capture,
            args: args
                .iter()
                .map(|a| subst_scalar(a, subst, budget))
                .collect::<Result<Vec<_>, _>>()?,
        },
        ScalarIrKind::RecordLit(fs) => ScalarIrKind::RecordLit(
            fs.iter()
                .map(|(k, v)| Ok((k.clone(), subst_scalar(v, subst, budget)?)))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        ScalarIrKind::RecordUpdate {
            base,
            assigns,
            removes,
            renames,
        } => ScalarIrKind::RecordUpdate {
            base: Box::new(subst_scalar(base, subst, budget)?),
            assigns: assigns
                .iter()
                .map(|(k, v)| Ok((k.clone(), subst_scalar(v, subst, budget)?)))
                .collect::<Result<Vec<_>, _>>()?,
            removes: removes.clone(),
            renames: renames.clone(),
        },
    };
    Ok(ScalarIr {
        kind,
        ty: s.ty.clone(),
    })
}

/// Converts a record-valued `ScalarIrKind::If` expression into a flat `RecordLit`
/// of per-field `If` expressions so pruning and SQL lowering can consume it.
pub fn normalize_record_scalar(
    s: &ScalarIr,
    budget: &mut AstBudget,
) -> Result<ScalarIr, RuntimeError> {
    if !matches!(s.kind, ScalarIrKind::If { .. }) {
        return Ok(s.clone());
    }
    let rpcql_core::Type::Record(rec) = &s.ty else {
        return Ok(s.clone());
    };
    let mut items = Vec::with_capacity(rec.fields.len());
    for (field, fty) in &rec.fields {
        let projected = project_field(s, field, fty, budget)?;
        items.push((field.clone(), projected));
    }
    Ok(ScalarIr {
        kind: ScalarIrKind::RecordLit(items),
        ty: s.ty.clone(),
    })
}

/// Projects `.field` out of a substituted record `ScalarIr`.
fn project_field(
    base: &ScalarIr,
    field: &str,
    fallback_ty: &rpcql_core::Type,
    budget: &mut AstBudget,
) -> Result<ScalarIr, RuntimeError> {
    match &base.kind {
        ScalarIrKind::Row(rid) => {
            budget.charge(1)?;
            let ty = match &base.ty {
                rpcql_core::Type::Record(r) => r
                    .fields
                    .get(field)
                    .cloned()
                    .filter(|t| !matches!(t, rpcql_core::Type::TypeParam { .. }))
                    .unwrap_or_else(|| fallback_ty.clone()),
                _ => fallback_ty.clone(),
            };
            Ok(ScalarIr {
                kind: ScalarIrKind::Col {
                    row: *rid,
                    field: field.to_string(),
                },
                ty,
            })
        }
        ScalarIrKind::RecordLit(fs) => {
            let Some((_, v)) = fs.iter().find(|(k, _)| k == field) else {
                return Err(RuntimeError::InternalTypeError(format!(
                    "missing field `{field}` in substituted record literal"
                )));
            };
            budget.count_scalar(v)?;
            Ok(v.clone())
        }
        ScalarIrKind::RecordUpdate {
            base: inner,
            assigns,
            removes,
            renames,
        } => {
            if let Some((_, v)) = assigns.iter().find(|(k, _)| k == field) {
                budget.count_scalar(v)?;
                return Ok(v.clone());
            }
            if let Some((from, _)) = renames.iter().find(|(_, to)| to == field) {
                return project_field(inner, from, fallback_ty, budget);
            }
            if removes.iter().any(|r| r == field) {
                return Err(RuntimeError::InternalTypeError(format!(
                    "field `{field}` was removed in substituted record update"
                )));
            }
            if renames.iter().any(|(from, _)| from == field) {
                return Err(RuntimeError::InternalTypeError(format!(
                    "field `{field}` was renamed away in substituted record update"
                )));
            }
            project_field(inner, field, fallback_ty, budget)
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            budget.charge(1)?;
            budget.count_scalar(cond)?;
            let then_p = project_field(then_expr, field, fallback_ty, budget)?;
            let else_p = project_field(else_expr, field, fallback_ty, budget)?;
            let ty = if matches!(then_p.ty, rpcql_core::Type::Maybe(_))
                || matches!(else_p.ty, rpcql_core::Type::Maybe(_))
            {
                rpcql_core::Type::maybe(then_p.ty.clone())
            } else {
                then_p.ty.clone()
            };
            Ok(ScalarIr {
                kind: ScalarIrKind::If {
                    cond: cond.clone(),
                    then_expr: Box::new(then_p),
                    else_expr: Box::new(else_p),
                },
                ty,
            })
        }
        _ => Err(RuntimeError::InternalTypeError(format!(
            "cannot project field `{field}` from non-record expression"
        ))),
    }
}

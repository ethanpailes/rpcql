use crate::ast::{Pattern, PatternKind};
use crate::infer::{InfType, TypeCtx};
use rpcql_core::{EnumDef, EnumId, EnumVariantKind, Literal, StructDef, StructId};
use std::collections::{HashMap, HashSet};

/// Normalized pattern used by Maranget-style exhaustiveness checking.
#[derive(Debug, Clone)]
enum Pat {
    Wild,
    Or(Vec<Pat>),
    Ctor(Ctor, Vec<Pat>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Ctor {
    Unit,
    Bool(bool),
    Tuple(usize),
    Struct(usize),
    EnumVariant(EnumId, usize),
    Unknown,
    /// Non-`unknown` wrapper used to decompose `Maybe<T>` during exhaustiveness checking.
    Present,
    Int(i64),
    Float(u64),
    Str(String),
}

impl Ctor {
    fn arity(&self, enums: &HashMap<EnumId, EnumDef>) -> usize {
        match self {
            Ctor::Unit | Ctor::Bool(_) | Ctor::Unknown | Ctor::Int(_) | Ctor::Float(_) | Ctor::Str(_) => 0,
            Ctor::Present => 1,
            Ctor::Tuple(n) | Ctor::Struct(n) => *n,
            Ctor::EnumVariant(eid, idx) => match &enums[eid].variants[*idx].kind {
                EnumVariantKind::Unit => 0,
                EnumVariantKind::Tuple(ts) => ts.len(),
                EnumVariantKind::Struct(fs) => fs.len(),
            },
        }
    }
}

/// Returns `true` if `unguarded_patterns` exhaustively cover `scrutinee_ty`.
pub fn is_exhaustive(
    scrutinee_ty: &InfType,
    unguarded_patterns: &[&Pattern],
    structs: &HashMap<StructId, StructDef>,
    enums: &HashMap<EnumId, EnumDef>,
    tctx: &mut TypeCtx,
) -> bool {
    let rows: Vec<Vec<Pat>> = unguarded_patterns
        .iter()
        .map(|p| vec![lower_pat(p, scrutinee_ty, structs, enums, tctx)])
        .collect();
    let wild_row = vec![Pat::Wild];
    let tys = vec![tctx.deep_resolve(scrutinee_ty)];
    !is_useful(&rows, &wild_row, &tys, structs, enums)
}

fn lower_pat(
    pat: &Pattern,
    ty: &InfType,
    structs: &HashMap<StructId, StructDef>,
    enums: &HashMap<EnumId, EnumDef>,
    tctx: &mut TypeCtx,
) -> Pat {
    let (ty, is_mat) = match tctx.deep_resolve(ty) {
        InfType::Materialized(inner) => (unwrap_materialized(*inner), true),
        other => (other, false),
    };
    match &ty {
        InfType::Error | InfType::Var(_) => return Pat::Wild,
        InfType::Maybe(inner) => match &pat.kind {
            PatternKind::Wildcard | PatternKind::Binding(_) => return Pat::Wild,
            PatternKind::Literal(Literal::Unknown) => return Pat::Ctor(Ctor::Unknown, vec![]),
            PatternKind::Or(ps) => {
                return Pat::Or(
                    ps.iter()
                        .map(|p| lower_pat(p, &ty, structs, enums, tctx))
                        .collect(),
                );
            }
            _ => {
                return Pat::Ctor(
                    Ctor::Present,
                    vec![lower_pat(pat, inner, structs, enums, tctx)],
                );
            }
        },
        _ => {}
    }

    match &pat.kind {
        PatternKind::Wildcard | PatternKind::Binding(_) => Pat::Wild,
        PatternKind::Or(ps) => Pat::Or(
            ps.iter()
                .map(|p| lower_pat(p, &ty, structs, enums, tctx))
                .collect(),
        ),
        PatternKind::Literal(lit) => match lit {
            Literal::Unit => Pat::Ctor(Ctor::Unit, vec![]),
            Literal::Bool(b) => Pat::Ctor(Ctor::Bool(*b), vec![]),
            Literal::Int(i) => Pat::Ctor(Ctor::Int(*i), vec![]),
            Literal::Float(f) => Pat::Ctor(Ctor::Float(f.to_bits()), vec![]),
            Literal::String(s) => Pat::Ctor(Ctor::Str(s.clone()), vec![]),
            Literal::Unknown => Pat::Ctor(Ctor::Unknown, vec![]),
        },
        PatternKind::Tuple(elems) => {
            if let InfType::Tuple(elem_tys) = &ty
                && elems.len() == elem_tys.len()
            {
                let subs = elems
                    .iter()
                    .zip(elem_tys.iter())
                    .map(|(p, t)| lower_pat(p, t, structs, enums, tctx))
                    .collect();
                Pat::Ctor(Ctor::Tuple(elems.len()), subs)
            } else {
                Pat::Wild
            }
        }
        PatternKind::UnitVariant(path) => {
            if let InfType::Enum { id, .. } = &ty {
                if path.segments.len() >= 2 {
                    let member = path.last();
                    if let Some(def) = enums.get(id) {
                        if let Some(idx) = def.variants.iter().position(|v| v.name == member.node)
                            && matches!(def.variants[idx].kind, EnumVariantKind::Unit)
                        {
                            return Pat::Ctor(Ctor::EnumVariant(*id, idx), vec![]);
                        }
                    }
                }
            }
            Pat::Wild
        }
        PatternKind::TupleVariant { path, elems } => {
            if let InfType::Enum { id, args, .. } = &ty {
                if path.segments.len() >= 2 {
                    let member = path.last();
                    if let Some(def) = enums.get(id) {
                        if let Some(idx) = def.variants.iter().position(|v| v.name == member.node) {
                            if let EnumVariantKind::Tuple(vtys) = &def.variants[idx].kind
                                && elems.len() == vtys.len()
                            {
                                let subs = elems
                                    .iter()
                                    .zip(vtys.iter())
                                    .map(|(p, t)| {
                                        let mut it = InfType::from_core(t).substitute_params(args);
                                        if is_mat {
                                            it = InfType::materialized(it);
                                        }
                                        lower_pat(p, &it, structs, enums, tctx)
                                    })
                                    .collect();
                                return Pat::Ctor(Ctor::EnumVariant(*id, idx), subs);
                            }
                        }
                    }
                }
            }
            Pat::Wild
        }
        PatternKind::StructOrVariant { path, fields, .. } => {
            let mut field_map: HashMap<&str, Option<&Pattern>> = HashMap::new();
            for f in fields {
                field_map.insert(f.name.node.as_str(), f.pattern.as_ref());
            }
            match &ty {
                InfType::Struct { id, args, .. } => {
                    if let Some(def) = structs.get(id) {
                        let subs = def
                            .fields
                            .iter()
                            .map(|sf| {
                                let mut it = InfType::from_core(&sf.ty).substitute_params(args);
                                if is_mat {
                                    it = InfType::materialized(it);
                                }
                                match field_map.get(sf.name.as_str()) {
                                    Some(Some(sub)) => lower_pat(sub, &it, structs, enums, tctx),
                                    _ => Pat::Wild,
                                }
                            })
                            .collect();
                        return Pat::Ctor(Ctor::Struct(def.fields.len()), subs);
                    }
                }
                InfType::Enum { id, args, .. } if path.segments.len() >= 2 => {
                    let member = path.last();
                    if let Some(def) = enums.get(id) {
                        if let Some(idx) = def.variants.iter().position(|v| v.name == member.node) {
                            if let EnumVariantKind::Struct(vfields) = &def.variants[idx].kind {
                                let subs = vfields
                                    .iter()
                                    .map(|sf| {
                                        let mut it =
                                            InfType::from_core(&sf.ty).substitute_params(args);
                                        if is_mat {
                                            it = InfType::materialized(it);
                                        }
                                        match field_map.get(sf.name.as_str()) {
                                            Some(Some(sub)) => {
                                                lower_pat(sub, &it, structs, enums, tctx)
                                            }
                                            _ => Pat::Wild,
                                        }
                                    })
                                    .collect();
                                return Pat::Ctor(Ctor::EnumVariant(*id, idx), subs);
                            }
                        }
                    }
                }
                _ => {}
            }
            Pat::Wild
        }
    }
}

fn is_useful(
    matrix: &[Vec<Pat>],
    row: &[Pat],
    tys: &[InfType],
    structs: &HashMap<StructId, StructDef>,
    enums: &HashMap<EnumId, EnumDef>,
) -> bool {
    if row.is_empty() {
        return matrix.is_empty();
    }
    match &row[0] {
        Pat::Or(alts) => alts.iter().any(|alt| {
            let mut r = vec![alt.clone()];
            r.extend_from_slice(&row[1..]);
            is_useful(matrix, &r, tys, structs, enums)
        }),
        Pat::Ctor(c, args) => {
            let arity = args.len();
            let spec_m = specialize_matrix(matrix, c, arity);
            let mut spec_r = args.clone();
            spec_r.extend_from_slice(&row[1..]);
            let mut spec_tys = ctor_arg_types(&tys[0], c, structs, enums);
            spec_tys.extend_from_slice(&tys[1..]);
            is_useful(&spec_m, &spec_r, &spec_tys, structs, enums)
        }
        Pat::Wild => {
            let mut present = HashSet::new();
            for r in matrix {
                collect_head_ctors(&r[0], &mut present);
            }
            if let Some(all) = all_ctors(&tys[0], structs, enums) {
                if all.is_empty() {
                    // Uninhabited type (e.g. empty enum): no witness exists.
                    return false;
                }
                if present.len() == all.len() {
                    return all.iter().any(|c| {
                        let arity = c.arity(enums);
                        let spec_m = specialize_matrix(matrix, c, arity);
                        let mut spec_r = vec![Pat::Wild; arity];
                        spec_r.extend_from_slice(&row[1..]);
                        let mut spec_tys = ctor_arg_types(&tys[0], c, structs, enums);
                        spec_tys.extend_from_slice(&tys[1..]);
                        is_useful(&spec_m, &spec_r, &spec_tys, structs, enums)
                    });
                }
            }
            // Incomplete signature (including empty `present` on recursive types) or open type: check default matrix.
            let def_m = default_matrix(matrix);
            is_useful(&def_m, &row[1..], &tys[1..], structs, enums)
        }
    }
}

fn collect_head_ctors(pat: &Pat, out: &mut HashSet<Ctor>) {
    match pat {
        Pat::Wild => {}
        Pat::Ctor(c, _) => {
            out.insert(c.clone());
        }
        Pat::Or(alts) => {
            for a in alts {
                collect_head_ctors(a, out);
            }
        }
    }
}

fn specialize_matrix(matrix: &[Vec<Pat>], ctor: &Ctor, arity: usize) -> Vec<Vec<Pat>> {
    let mut out = Vec::new();
    for row in matrix {
        specialize_row(row, ctor, arity, &mut out);
    }
    out
}

fn specialize_row(row: &[Pat], ctor: &Ctor, arity: usize, out: &mut Vec<Vec<Pat>>) {
    match &row[0] {
        Pat::Ctor(c, args) if c == ctor => {
            let mut r = args.clone();
            r.extend_from_slice(&row[1..]);
            out.push(r);
        }
        Pat::Wild => {
            let mut r = vec![Pat::Wild; arity];
            r.extend_from_slice(&row[1..]);
            out.push(r);
        }
        Pat::Or(alts) => {
            for alt in alts {
                let mut r = vec![alt.clone()];
                r.extend_from_slice(&row[1..]);
                specialize_row(&r, ctor, arity, out);
            }
        }
        Pat::Ctor(_, _) => {}
    }
}

fn default_matrix(matrix: &[Vec<Pat>]) -> Vec<Vec<Pat>> {
    let mut out = Vec::new();
    for row in matrix {
        default_row(row, &mut out);
    }
    out
}

fn default_row(row: &[Pat], out: &mut Vec<Vec<Pat>>) {
    match &row[0] {
        Pat::Wild => out.push(row[1..].to_vec()),
        Pat::Or(alts) => {
            for alt in alts {
                let mut r = vec![alt.clone()];
                r.extend_from_slice(&row[1..]);
                default_row(&r, out);
            }
        }
        Pat::Ctor(_, _) => {}
    }
}

fn unwrap_materialized(ty: InfType) -> InfType {
    match ty {
        InfType::Materialized(inner) => unwrap_materialized(*inner),
        InfType::First(inner) => InfType::maybe(unwrap_materialized(*inner)),
        InfType::One(inner) => unwrap_materialized(*inner),
        InfType::Rel(inner) => InfType::list(unwrap_materialized(*inner)),
        InfType::Mod(inner) => match *inner {
            InfType::Rel(row) => InfType::list(unwrap_materialized(*row)),
            other => unwrap_materialized(other),
        },
        other => other,
    }
}

/// Returns `Some(ctors)` for closed/finite-constructor types, `None` for open scalar types.
fn all_ctors(
    ty: &InfType,
    structs: &HashMap<StructId, StructDef>,
    enums: &HashMap<EnumId, EnumDef>,
) -> Option<Vec<Ctor>> {
    match ty {
        InfType::Materialized(inner) => {
            all_ctors(&unwrap_materialized((**inner).clone()), structs, enums)
        }
        InfType::Unit => Some(vec![Ctor::Unit]),
        InfType::Scalar(s) if s.as_str() == "bool" => {
            Some(vec![Ctor::Bool(true), Ctor::Bool(false)])
        }
        InfType::Maybe(_) => Some(vec![Ctor::Unknown, Ctor::Present]),
        InfType::Tuple(ts) => Some(vec![Ctor::Tuple(ts.len())]),
        InfType::Struct { id, .. } => {
            let n = structs.get(id).map(|s| s.fields.len()).unwrap_or(0);
            Some(vec![Ctor::Struct(n)])
        }
        InfType::Enum { id, .. } => {
            let def = enums.get(id)?;
            Some(
                (0..def.variants.len())
                    .map(|i| Ctor::EnumVariant(*id, i))
                    .collect(),
            )
        }
        _ => None,
    }
}

fn ctor_arg_types(
    ty: &InfType,
    ctor: &Ctor,
    structs: &HashMap<StructId, StructDef>,
    enums: &HashMap<EnumId, EnumDef>,
) -> Vec<InfType> {
    match (ty, ctor) {
        (InfType::Materialized(inner), _) => {
            ctor_arg_types(&unwrap_materialized((**inner).clone()), ctor, structs, enums)
                .into_iter()
                .map(InfType::materialized)
                .collect()
        }
        (InfType::Maybe(inner), Ctor::Present) => vec![(**inner).clone()],
        (InfType::Tuple(ts), Ctor::Tuple(_)) => ts.clone(),
        (InfType::Struct { id, args, .. }, Ctor::Struct(_)) => structs
            .get(id)
            .map(|def| {
                def.fields
                    .iter()
                    .map(|f| InfType::from_core(&f.ty).substitute_params(args))
                    .collect()
            })
            .unwrap_or_default(),
        (InfType::Enum { id, args, .. }, Ctor::EnumVariant(_, idx)) => enums
            .get(id)
            .map(|def| match &def.variants[*idx].kind {
                EnumVariantKind::Unit => vec![],
                EnumVariantKind::Tuple(ts) => ts
                    .iter()
                    .map(|t| InfType::from_core(t).substitute_params(args))
                    .collect(),
                EnumVariantKind::Struct(fs) => fs
                    .iter()
                    .map(|f| InfType::from_core(&f.ty).substitute_params(args))
                    .collect(),
            })
            .unwrap_or_default(),
        _ => vec![],
    }
}

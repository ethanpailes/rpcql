use crate::ast::*;
use arbitrary::{Result, Unstructured};
use rpcql_core::{BinOp, Literal, SortDir, Span, Spanned, UnOp, UnknownsOrder};

const IDENTS: &[&str] = &[
    "a", "b", "c", "x", "y", "foo", "bar", "id", "name", "is", "not", "asc", "desc", "users",
    "orders", "Foo", "Bar", "Mode", "Opt", "Result", "type", "match", "in", "mod",
];

const REL_OPS: &[&str] = &[
    "filter",
    "map",
    "inner_join",
    "left_join",
    "right_join",
    "outer_join",
    "cross_join",
    "limit",
    "offset",
    "distinct",
    "union",
    "union_all",
    "intersect",
    "except",
];

const BIN_OPS: &[BinOp] = &[
    BinOp::Add,
    BinOp::Sub,
    BinOp::Mul,
    BinOp::Div,
    BinOp::Mod,
    BinOp::Eq,
    BinOp::Ne,
    BinOp::Lt,
    BinOp::Le,
    BinOp::Gt,
    BinOp::Ge,
    BinOp::And,
    BinOp::Or,
    BinOp::Coalesce,
    BinOp::In,
];

const Q_BIN_OPS: &[BinOp] = &[
    BinOp::Add,
    BinOp::Sub,
    BinOp::Mul,
    BinOp::Div,
    BinOp::Mod,
    BinOp::Eq,
    BinOp::Ne,
    BinOp::Lt,
    BinOp::Le,
    BinOp::Gt,
    BinOp::Ge,
    BinOp::And,
    BinOp::Or,
    BinOp::Coalesce,
];

fn z() -> Span {
    Span::default()
}

fn gen_ident(u: &mut Unstructured<'_>) -> Result<Ident> {
    let s = *u.choose(IDENTS)?;
    Ok(Spanned::new(s.to_string(), z()))
}

fn gen_rel_op_name(u: &mut Unstructured<'_>) -> Result<Ident> {
    let s = *u.choose(REL_OPS)?;
    Ok(Spanned::new(s.to_string(), z()))
}

fn gen_type_path(u: &mut Unstructured<'_>, allow_member: bool) -> Result<TypePath> {
    let mut segments = vec![gen_ident(u)?];
    if allow_member {
        let extra = u.int_in_range(0..=2)?;
        for _ in 0..extra {
            segments.push(gen_ident(u)?);
        }
    }
    Ok(TypePath { segments })
}

fn gen_doc(u: &mut Unstructured<'_>) -> Result<Option<String>> {
    if !u.arbitrary::<bool>()? {
        return Ok(None);
    }
    let lines = u.int_in_range(1..=3)?;
    let mut parts = Vec::with_capacity(lines);
    for _ in 0..lines {
        let choice = u.int_in_range(0..=4)?;
        parts.push(match choice {
            0 => "",
            1 => "Docs line.",
            2 => "/leading slash",
            3 => "/// triple slash",
            _ => "hello world 123",
        });
    }
    Ok(Some(parts.join("\n")))
}

fn gen_string(u: &mut Unstructured<'_>) -> Result<String> {
    let len = u.int_in_range(0..=12)?;
    let mut s = String::with_capacity(len);
    for _ in 0..len {
        let c = match u.int_in_range(0..=10)? {
            0 => 'a',
            1 => 'z',
            2 => ' ',
            3 => '"',
            4 => '\\',
            5 => '\n',
            6 => '\r',
            7 => '\t',
            8 => '\0',
            9 => 'é',
            _ => '\x07',
        };
        s.push(c);
    }
    Ok(s)
}

fn gen_float(u: &mut Unstructured<'_>, allow_neg: bool) -> Result<f64> {
    let whole = u.int_in_range(0..=1000)? as f64;
    let frac = u.int_in_range(0..=999)? as f64 / 1000.0;
    let mut v = whole + frac;
    if allow_neg && v > 0.0 && u.arbitrary::<bool>()? {
        v = -v;
    }
    Ok(v)
}

fn gen_expr_lit(u: &mut Unstructured<'_>, allow_unit: bool) -> Result<Literal> {
    let max = if allow_unit { 5 } else { 4 };
    Ok(match u.int_in_range(0..=max)? {
        0 => Literal::Int(u.int_in_range(0..=1_000_000)?),
        1 => Literal::Float(gen_float(u, false)?),
        2 => Literal::String(gen_string(u)?),
        3 => Literal::Bool(u.arbitrary()?),
        4 => Literal::Unknown,
        _ => Literal::Unit,
    })
}

fn gen_pat_lit(u: &mut Unstructured<'_>) -> Result<Literal> {
    Ok(match u.int_in_range(0..=5)? {
        0 => Literal::Int(u.int_in_range(-1_000_000..=1_000_000)?),
        1 => Literal::Float(gen_float(u, true)?),
        2 => Literal::String(gen_string(u)?),
        3 => Literal::Bool(u.arbitrary()?),
        4 => Literal::Unknown,
        _ => Literal::Unit,
    })
}

/// Generates a syntactically valid, depth-bounded `Program` AST from fuzzer bytes.
pub fn gen_program(u: &mut Unstructured<'_>) -> Result<Program> {
    let n = u.int_in_range(0..=5)?;
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        items.push(gen_item(u)?);
    }
    Ok(Program { items })
}

fn gen_import(u: &mut Unstructured<'_>) -> Result<ImportDecl> {
    if u.arbitrary()? {
        Ok(ImportDecl::Table {
            name: gen_ident(u)?,
            span: z(),
        })
    } else {
        let path = gen_type_path(u, true)?;
        let alias = if u.arbitrary()? {
            Some(gen_ident(u)?)
        } else {
            None
        };
        Ok(ImportDecl::ModuleOrSymbol {
            path,
            alias,
            span: z(),
        })
    }
}

fn gen_type_params(u: &mut Unstructured<'_>) -> Result<Vec<Ident>> {
    let n = u.int_in_range(0..=2)?;
    (0..n).map(|_| gen_ident(u)).collect()
}

fn gen_struct_field(u: &mut Unstructured<'_>, depth: usize) -> Result<StructField> {
    Ok(StructField {
        doc: gen_doc(u)?,
        name: gen_ident(u)?,
        ty: gen_type_expr(u, depth)?,
        span: z(),
    })
}

fn gen_param(u: &mut Unstructured<'_>, depth: usize) -> Result<Param> {
    Ok(Param {
        pattern: gen_irref_pattern(u, depth)?,
        ty: gen_type_expr(u, depth)?,
        span: z(),
    })
}

fn gen_item(u: &mut Unstructured<'_>) -> Result<Item> {
    let d = 3;
    match u.int_in_range(0..=5)? {
        0 => Ok(Item::Import(gen_import(u)?)),
        1 => Ok(Item::TypeAlias(TypeAliasDecl {
            doc: gen_doc(u)?,
            name: gen_ident(u)?,
            type_params: gen_type_params(u)?,
            ty: gen_type_expr(u, d)?,
            span: z(),
        })),
        2 => {
            let nf = u.int_in_range(0..=3)?;
            let fields = (0..nf)
                .map(|_| gen_struct_field(u, d - 1))
                .collect::<Result<_>>()?;
            Ok(Item::Struct(StructDecl {
                doc: gen_doc(u)?,
                name: gen_ident(u)?,
                type_params: gen_type_params(u)?,
                fields,
                span: z(),
            }))
        }
        3 => {
            let nv = u.int_in_range(0..=3)?;
            let mut variants = Vec::with_capacity(nv);
            for _ in 0..nv {
                let kind = match u.int_in_range(0..=2)? {
                    0 => EnumVariantKind::Unit,
                    1 => {
                        let nt = u.int_in_range(0..=2)?;
                        EnumVariantKind::Tuple(
                            (0..nt)
                                .map(|_| gen_type_expr(u, d - 1))
                                .collect::<Result<_>>()?,
                        )
                    }
                    _ => {
                        let nf = u.int_in_range(0..=2)?;
                        EnumVariantKind::Struct(
                            (0..nf)
                                .map(|_| gen_struct_field(u, d - 1))
                                .collect::<Result<_>>()?,
                        )
                    }
                };
                variants.push(EnumVariant {
                    doc: gen_doc(u)?,
                    name: gen_ident(u)?,
                    kind,
                    span: z(),
                });
            }
            Ok(Item::Enum(EnumDecl {
                doc: gen_doc(u)?,
                name: gen_ident(u)?,
                type_params: gen_type_params(u)?,
                variants,
                span: z(),
            }))
        }
        4 => {
            let np = u.int_in_range(0..=3)?;
            let params = (0..np).map(|_| gen_param(u, 2)).collect::<Result<_>>()?;
            let ret_type = if u.arbitrary()? {
                Some(gen_type_expr(u, 2)?)
            } else {
                None
            };
            Ok(Item::Fn(FnDecl {
                doc: gen_doc(u)?,
                name: gen_ident(u)?,
                type_params: gen_type_params(u)?,
                params,
                ret_type,
                body: gen_block(u, 3)?,
                span: z(),
            }))
        }
        _ => {
            let np = u.int_in_range(0..=3)?;
            let params = (0..np).map(|_| gen_param(u, 2)).collect::<Result<_>>()?;
            let ret_type = if u.arbitrary()? {
                Some(gen_type_expr(u, 2)?)
            } else {
                None
            };
            Ok(Item::Query(QueryDecl {
                doc: gen_doc(u)?,
                name: gen_ident(u)?,
                type_params: gen_type_params(u)?,
                params,
                ret_type,
                body: gen_block(u, 3)?,
                span: z(),
            }))
        }
    }
}

fn gen_type_expr(u: &mut Unstructured<'_>, depth: usize) -> Result<TypeExpr> {
    let kind = if depth == 0 {
        match u.int_in_range(0..=1)? {
            0 => TypeExprKind::Unit,
            _ => TypeExprKind::Named {
                path: gen_type_path(u, true)?,
                args: vec![],
            },
        }
    } else {
        match u.int_in_range(0..=9)? {
            0 => TypeExprKind::Unit,
            1 => {
                let na = u.int_in_range(0..=2)?;
                let args = (0..na)
                    .map(|_| gen_type_expr(u, depth - 1))
                    .collect::<Result<_>>()?;
                TypeExprKind::Named {
                    path: gen_type_path(u, true)?,
                    args,
                }
            }
            2 => TypeExprKind::Typeof(Box::new(gen_expr(u, depth - 1)?)),
            3 => TypeExprKind::Rowof(Box::new(gen_expr(u, depth - 1)?)),
            4 => {
                let nf = u.int_in_range(0..=3)?;
                let fields = (0..nf)
                    .map(|_| Ok((gen_ident(u)?, gen_type_expr(u, depth - 1)?)))
                    .collect::<Result<_>>()?;
                TypeExprKind::Record(fields)
            }
            5 => {
                let base = gen_type_expr(u, depth - 1)?;
                let nc = u.int_in_range(0..=3)?;
                let mut clauses = Vec::with_capacity(nc);
                for _ in 0..nc {
                    clauses.push(match u.int_in_range(0..=2)? {
                        0 => RecordTypeClause::Assign {
                            name: gen_ident(u)?,
                            ty: gen_type_expr(u, depth - 1)?,
                        },
                        1 => RecordTypeClause::Remove(gen_ident(u)?),
                        _ => RecordTypeClause::Rename {
                            from: gen_ident(u)?,
                            to: gen_ident(u)?,
                        },
                    });
                }
                TypeExprKind::RecordUpdate {
                    base: Box::new(base),
                    clauses,
                }
            }
            6 => {
                let nt = u.int_in_range(1..=3)?;
                let items = (0..nt)
                    .map(|_| gen_type_expr(u, depth - 1))
                    .collect::<Result<_>>()?;
                TypeExprKind::Tuple(items)
            }
            7 => {
                let inner = Box::new(gen_type_expr(u, depth - 1)?);
                if u.arbitrary()? {
                    TypeExprKind::Rel(inner)
                } else {
                    TypeExprKind::Ptr(inner)
                }
            }
            8 => {
                let np = u.int_in_range(0..=2)?;
                let params = (0..np)
                    .map(|_| gen_type_expr(u, depth - 1))
                    .collect::<Result<_>>()?;
                let ret = gen_type_expr(u, depth - 1)?;
                TypeExprKind::Fn {
                    params,
                    ret: Box::new(ret),
                }
            }
            _ => TypeExprKind::Callback {
                param: Box::new(gen_type_expr(u, depth - 1)?),
                ret: Box::new(gen_type_expr(u, depth - 1)?),
            },
        }
    };
    Ok(TypeExpr { kind, span: z() })
}

fn gen_irref_pattern(u: &mut Unstructured<'_>, depth: usize) -> Result<Pattern> {
    let kind = if depth == 0 {
        match u.int_in_range(0..=2)? {
            0 => PatternKind::Wildcard,
            1 => PatternKind::Literal(Literal::Unit),
            _ => PatternKind::Binding(gen_ident(u)?),
        }
    } else {
        match u.int_in_range(0..=4)? {
            0 => PatternKind::Wildcard,
            1 => PatternKind::Literal(Literal::Unit),
            2 => PatternKind::Binding(gen_ident(u)?),
            3 => {
                let n = u.int_in_range(1..=3)?;
                PatternKind::Tuple(
                    (0..n)
                        .map(|_| gen_irref_pattern(u, depth - 1))
                        .collect::<Result<_>>()?,
                )
            }
            _ => {
                let nf = u.int_in_range(0..=2)?;
                let mut fields = Vec::with_capacity(nf);
                for _ in 0..nf {
                    let pattern = if u.arbitrary()? {
                        Some(gen_irref_pattern(u, depth - 1)?)
                    } else {
                        None
                    };
                    fields.push(StructPatternField {
                        name: gen_ident(u)?,
                        pattern,
                        span: z(),
                    });
                }
                PatternKind::StructOrVariant {
                    path: gen_type_path(u, false)?,
                    fields,
                    rest: u.arbitrary()?,
                }
            }
        }
    };
    Ok(Pattern { kind, span: z() })
}

fn gen_single_match_pattern(u: &mut Unstructured<'_>, depth: usize) -> Result<Pattern> {
    let kind = if depth == 0 {
        match u.int_in_range(0..=3)? {
            0 => PatternKind::Wildcard,
            1 => PatternKind::Binding(gen_ident(u)?),
            2 => PatternKind::Literal(gen_pat_lit(u)?),
            _ => PatternKind::UnitVariant(TypePath {
                segments: vec![gen_ident(u)?, gen_ident(u)?],
            }),
        }
    } else {
        match u.int_in_range(0..=6)? {
            0 => PatternKind::Wildcard,
            1 => PatternKind::Binding(gen_ident(u)?),
            2 => PatternKind::Literal(gen_pat_lit(u)?),
            3 => PatternKind::UnitVariant(TypePath {
                segments: vec![gen_ident(u)?, gen_ident(u)?],
            }),
            4 => {
                let n = u.int_in_range(1..=3)?;
                PatternKind::Tuple(
                    (0..n)
                        .map(|_| gen_match_pattern(u, depth - 1))
                        .collect::<Result<_>>()?,
                )
            }
            5 => {
                let n = u.int_in_range(0..=2)?;
                PatternKind::TupleVariant {
                    path: TypePath {
                        segments: vec![gen_ident(u)?, gen_ident(u)?],
                    },
                    elems: (0..n)
                        .map(|_| gen_match_pattern(u, depth - 1))
                        .collect::<Result<_>>()?,
                }
            }
            _ => {
                let nf = u.int_in_range(0..=2)?;
                let mut fields = Vec::with_capacity(nf);
                for _ in 0..nf {
                    let pattern = if u.arbitrary()? {
                        Some(gen_match_pattern(u, depth - 1)?)
                    } else {
                        None
                    };
                    fields.push(StructPatternField {
                        name: gen_ident(u)?,
                        pattern,
                        span: z(),
                    });
                }
                PatternKind::StructOrVariant {
                    path: gen_type_path(u, true)?,
                    fields,
                    rest: u.arbitrary()?,
                }
            }
        }
    };
    Ok(Pattern { kind, span: z() })
}

fn gen_match_pattern(u: &mut Unstructured<'_>, depth: usize) -> Result<Pattern> {
    if depth > 0 && u.int_in_range(0..=4)? == 0 {
        let n = u.int_in_range(2..=3)?;
        let alts = (0..n)
            .map(|_| gen_single_match_pattern(u, depth - 1))
            .collect::<Result<_>>()?;
        Ok(Pattern {
            kind: PatternKind::Or(alts),
            span: z(),
        })
    } else {
        gen_single_match_pattern(u, depth)
    }
}

fn gen_block(u: &mut Unstructured<'_>, depth: usize) -> Result<Block> {
    let ns = if depth == 0 { 0 } else { u.int_in_range(0..=4)? };
    let mut stmts = Vec::with_capacity(ns);
    for _ in 0..ns {
        let mut s = gen_stmt(u, depth - 1)?;
        // `while 0 {}` followed by `;` parses as a single `has_semi: true` statement.
        if matches!(s, Stmt::Empty(_))
            && matches!(stmts.last(), Some(Stmt::Expr { has_semi: false, .. }))
        {
            s = Stmt::Break(z());
        }
        stmts.push(s);
    }
    let tail = if u.arbitrary()? {
        Some(Box::new(gen_expr(u, depth)?))
    } else {
        // Ensure a trailing block-like expr without `;` isn't re-parsed as `tail`.
        if let Some(Stmt::Expr { has_semi, .. }) = stmts.last_mut() {
            *has_semi = true;
        }
        None
    };
    Ok(Block {
        stmts,
        tail,
        span: z(),
    })
}

fn gen_stmt(u: &mut Unstructured<'_>, depth: usize) -> Result<Stmt> {
    match u.int_in_range(0..=7)? {
        0 => Ok(Stmt::Empty(z())),
        1 => Ok(Stmt::Import(gen_import(u)?)),
        2 => {
            let mutable = u.arbitrary()?;
            let ty = if u.arbitrary()? {
                Some(gen_type_expr(u, depth.min(2))?)
            } else {
                None
            };
            Ok(Stmt::Let {
                pattern: gen_irref_pattern(u, depth.min(2))?,
                ty,
                value: gen_expr(u, depth)?,
                mutable,
                span: z(),
            })
        }
        3 => {
            let ty = if u.arbitrary()? {
                Some(gen_type_expr(u, depth.min(2))?)
            } else {
                None
            };
            Ok(Stmt::LetElse {
                pattern: gen_match_pattern(u, depth.min(2))?,
                ty,
                value: gen_expr(u, depth)?,
                else_block: gen_block(u, depth)?,
                span: z(),
            })
        }
        4 => {
            let mut target = LValue::Local(gen_ident(u)?);
            let nsteps = u.int_in_range(0..=3)?;
            for _ in 0..nsteps {
                if u.arbitrary()? {
                    target = LValue::Deref(Box::new(target));
                } else {
                    target = LValue::Field {
                        base: Box::new(target),
                        field: gen_ident(u)?,
                    };
                }
            }
            Ok(Stmt::Assign {
                target,
                value: gen_expr(u, depth)?,
                span: z(),
            })
        }
        5 => {
            let value = if u.arbitrary()? {
                Some(gen_expr(u, depth)?)
            } else {
                None
            };
            Ok(Stmt::Return { value, span: z() })
        }
        6 => Ok(if u.arbitrary()? {
            Stmt::Break(z())
        } else {
            Stmt::Continue(z())
        }),
        _ => {
            let expr = gen_expr(u, depth)?;
            let has_semi = if expr.is_block_like() {
                u.arbitrary()?
            } else {
                true
            };
            Ok(Stmt::Expr {
                expr,
                has_semi,
                span: z(),
            })
        }
    }
}

fn gen_else(u: &mut Unstructured<'_>, depth: usize) -> Result<Option<Box<Expr>>> {
    match u.int_in_range(0..=2)? {
        0 => Ok(None),
        1 => Ok(Some(Box::new(Expr {
            kind: ExprKind::Block(gen_block(u, depth)?),
            span: z(),
        }))),
        _ => Ok(Some(Box::new(gen_if_expr(u, depth)?))),
    }
}

fn gen_if_expr(u: &mut Unstructured<'_>, depth: usize) -> Result<Expr> {
    let kind = if u.arbitrary()? {
        ExprKind::IfLet {
            pattern: gen_match_pattern(u, depth.min(2))?,
            value: Box::new(gen_expr(u, depth)?),
            then_block: gen_block(u, depth)?,
            else_expr: gen_else(u, depth)?,
        }
    } else {
        ExprKind::If {
            cond: Box::new(gen_expr(u, depth)?),
            then_block: gen_block(u, depth)?,
            else_expr: gen_else(u, depth)?,
        }
    };
    Ok(Expr { kind, span: z() })
}

fn gen_expr(u: &mut Unstructured<'_>, depth: usize) -> Result<Expr> {
    let kind = if depth == 0 {
        match u.int_in_range(0..=2)? {
            0 => ExprKind::Literal(gen_expr_lit(u, true)?),
            1 => ExprKind::Path(gen_type_path(u, true)?),
            _ => ExprKind::ModNoop,
        }
    } else {
        let d = depth - 1;
        match u.int_in_range(0..=19)? {
            0 => ExprKind::Literal(gen_expr_lit(u, true)?),
            1 => ExprKind::Path(gen_type_path(u, true)?),
            2 => {
                let nf = u.int_in_range(0..=3)?;
                let mut fields = Vec::with_capacity(nf);
                for _ in 0..nf {
                    let value = if u.arbitrary()? {
                        Some(gen_expr(u, d)?)
                    } else {
                        None
                    };
                    fields.push(StructLitField {
                        name: gen_ident(u)?,
                        value,
                        span: z(),
                    });
                }
                ExprKind::StructLit {
                    path: gen_type_path(u, true)?,
                    fields,
                }
            }
            3 => {
                let n = u.int_in_range(0..=3)?;
                ExprKind::ListLit((0..n).map(|_| gen_expr(u, d)).collect::<Result<_>>()?)
            }
            4 => {
                let n = u.int_in_range(1..=3)?;
                ExprKind::TupleLit((0..n).map(|_| gen_expr(u, d)).collect::<Result<_>>()?)
            }
            5 => ExprKind::Ascribe {
                expr: Box::new(gen_expr(u, d)?),
                ty: gen_type_expr(u, d)?,
            },
            6 => ExprKind::FieldAccess {
                base: Box::new(gen_expr(u, d)?),
                field: gen_ident(u)?,
            },
            7 => ExprKind::TupleAccess {
                base: Box::new(gen_expr(u, d)?),
                index: u.int_in_range(0..=5)?,
                index_span: z(),
            },
            8 => {
                let na = u.int_in_range(0..=3)?;
                ExprKind::Call {
                    callee: Box::new(gen_expr(u, d)?),
                    args: (0..na).map(|_| gen_expr(u, d)).collect::<Result<_>>()?,
                }
            }
            9 => {
                let base = Box::new(gen_expr(u, d)?);
                let op = match u.int_in_range(0..=5)? {
                    0 => {
                        let nk = u.int_in_range(1..=3)?;
                        RelOpCall::GroupBy {
                            keys: (0..nk).map(|_| gen_ident(u)).collect::<Result<_>>()?,
                            proj: gen_query_callback(u, d)?,
                            span: z(),
                        }
                    }
                    1 => RelOpCall::Aggregate {
                        proj: gen_query_callback(u, d)?,
                        span: z(),
                    },
                    2 => {
                        let nk = u.int_in_range(1..=3)?;
                        let mut keys = Vec::with_capacity(nk);
                        for _ in 0..nk {
                            let dir = if u.arbitrary()? {
                                SortDir::Asc
                            } else {
                                SortDir::Desc
                            };
                            let unknowns = if u.arbitrary()? {
                                UnknownsOrder::First
                            } else {
                                UnknownsOrder::Last
                            };
                            keys.push(SortKey {
                                field: gen_ident(u)?,
                                dir,
                                unknowns,
                                span: z(),
                            });
                        }
                        RelOpCall::Sort { keys, span: z() }
                    }
                    3 => {
                        let nt = u.int_in_range(0..=2)?;
                        let target = (0..nt).map(|_| gen_ident(u)).collect::<Result<_>>()?;
                        let updater = if u.arbitrary()? {
                            Some(Box::new(gen_expr(u, d)?))
                        } else {
                            None
                        };
                        RelOpCall::OnConflict {
                            target,
                            updater,
                            span: z(),
                        }
                    }
                    4 => {
                        let np = u.int_in_range(0..=2)?;
                        let partition_by = (0..np).map(|_| gen_ident(u)).collect::<Result<_>>()?;
                        let ns = u.int_in_range(0..=2)?;
                        let mut order_by = Vec::with_capacity(ns);
                        for _ in 0..ns {
                            let dir = if u.arbitrary()? {
                                SortDir::Asc
                            } else {
                                SortDir::Desc
                            };
                            let unknowns = if u.arbitrary()? {
                                UnknownsOrder::First
                            } else {
                                UnknownsOrder::Last
                            };
                            order_by.push(SortKey {
                                field: gen_ident(u)?,
                                dir,
                                unknowns,
                                span: z(),
                            });
                        }
                        let frame = if u.arbitrary()? {
                            let mode = if u.arbitrary()? {
                                rpcql_core::WindowFrameMode::Rows
                            } else {
                                rpcql_core::WindowFrameMode::Range
                            };
                            let start = match u.int_in_range(0..=3)? {
                                0 => rpcql_core::WindowFrameBound::UnboundedPreceding,
                                1 => rpcql_core::WindowFrameBound::Preceding(u.int_in_range(1..=10)?),
                                2 => rpcql_core::WindowFrameBound::CurrentRow,
                                _ => rpcql_core::WindowFrameBound::Following(u.int_in_range(1..=10)?),
                            };
                            let end = match u.int_in_range(0..=3)? {
                                0 => rpcql_core::WindowFrameBound::Preceding(u.int_in_range(1..=10)?),
                                1 => rpcql_core::WindowFrameBound::CurrentRow,
                                2 => rpcql_core::WindowFrameBound::Following(u.int_in_range(1..=10)?),
                                _ => rpcql_core::WindowFrameBound::UnboundedFollowing,
                            };
                            Some(Spanned::new(
                                rpcql_core::WindowFrame { mode, start, end },
                                z(),
                            ))
                        } else {
                            None
                        };
                        RelOpCall::Window {
                            partition_by,
                            order_by,
                            frame,
                            proj: gen_query_callback(u, d)?,
                            span: z(),
                        }
                    }
                    _ => {
                        let na = u.int_in_range(0..=3)?;
                        RelOpCall::Named {
                            name: gen_rel_op_name(u)?,
                            args: (0..na).map(|_| gen_expr(u, d)).collect::<Result<_>>()?,
                            span: z(),
                        }
                    }
                };
                ExprKind::RelOp { base, op }
            }
            10 => match u.int_in_range(0..=3)? {
                0 => ExprKind::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(gen_expr(u, d)?),
                },
                1 => ExprKind::Unary {
                    op: UnOp::Not,
                    expr: Box::new(gen_expr(u, d)?),
                },
                2 => ExprKind::AddrOf(Box::new(gen_expr(u, d)?)),
                _ => ExprKind::Deref(Box::new(gen_expr(u, d)?)),
            },
            11 => ExprKind::Binary {
                op: *u.choose(BIN_OPS)?,
                left: Box::new(gen_expr(u, d)?),
                right: Box::new(gen_expr(u, d)?),
            },
            12 => {
                let np = u.int_in_range(0..=2)?;
                let mut params = Vec::with_capacity(np);
                for _ in 0..np {
                    let ty = if u.arbitrary()? {
                        Some(gen_type_expr(u, d.min(1))?)
                    } else {
                        None
                    };
                    params.push(LambdaParam {
                        pattern: gen_irref_pattern(u, d.min(1))?,
                        ty,
                        span: z(),
                    });
                }
                let (ret_type, body) = if u.arbitrary()? {
                    (
                        Some(gen_type_expr(u, d.min(1))?),
                        Expr {
                            kind: ExprKind::Block(gen_block(u, d)?),
                            span: z(),
                        },
                    )
                } else {
                    (None, gen_expr(u, d)?)
                };
                ExprKind::ScriptLambda {
                    params,
                    ret_type,
                    body: Box::new(body),
                }
            }
            13 => ExprKind::QueryCallback(gen_query_callback(u, d)?),
            14 => ExprKind::Block(gen_block(u, d)?),
            15 => return gen_if_expr(u, d),
            16 => {
                let na = u.int_in_range(0..=3)?;
                let mut arms = Vec::with_capacity(na);
                for _ in 0..na {
                    let guard = if u.arbitrary()? {
                        Some(gen_expr(u, d)?)
                    } else {
                        None
                    };
                    arms.push(MatchArm {
                        pattern: gen_match_pattern(u, d.min(2))?,
                        guard,
                        body: gen_expr(u, d)?,
                        span: z(),
                    });
                }
                ExprKind::Match {
                    scrutinee: Box::new(gen_expr(u, d)?),
                    arms,
                }
            }
            17 => ExprKind::While {
                cond: Box::new(gen_expr(u, d)?),
                body: gen_block(u, d)?,
            },
            18 => ExprKind::For {
                pattern: gen_irref_pattern(u, d.min(1))?,
                iter: Box::new(gen_expr(u, d)?),
                body: gen_block(u, d)?,
            },
            _ => ExprKind::ModNoop,
        }
    };
    Ok(Expr { kind, span: z() })
}

fn gen_query_callback(u: &mut Unstructured<'_>, depth: usize) -> Result<QueryCallback> {
    let ty = if u.arbitrary()? {
        Some(gen_type_expr(u, depth.min(1))?)
    } else {
        None
    };
    Ok(QueryCallback {
        pattern: gen_irref_pattern(u, depth.min(1))?,
        ty,
        body: Box::new(gen_qexpr(u, depth)?),
        span: z(),
    })
}

fn gen_qexpr(u: &mut Unstructured<'_>, depth: usize) -> Result<QExpr> {
    let kind = if depth == 0 {
        match u.int_in_range(0..=1)? {
            0 => QExprKind::Literal(gen_expr_lit(u, false)?),
            _ => QExprKind::Ident(gen_ident(u)?),
        }
    } else {
        let d = depth - 1;
        match u.int_in_range(0..=11)? {
            0 => QExprKind::Literal(gen_expr_lit(u, false)?),
            1 => QExprKind::Ident(gen_ident(u)?),
            2 => {
                let na = u.int_in_range(0..=3)?;
                QExprKind::Call {
                    name: gen_ident(u)?,
                    args: (0..na).map(|_| gen_qexpr(u, d)).collect::<Result<_>>()?,
                }
            }
            3 => {
                let ni = u.int_in_range(0..=3)?;
                let mut items = Vec::with_capacity(ni);
                for _ in 0..ni {
                    match u.int_in_range(0..=2)? {
                        0 => items.push(RecordLitItem::Assign {
                            name: gen_ident(u)?,
                            value: gen_qexpr(u, d)?,
                        }),
                        1 => items.push(RecordLitItem::Shorthand {
                            base: gen_ident(u)?,
                            field: gen_ident(u)?,
                        }),
                        _ => items.push(RecordLitItem::BareShorthand(gen_ident(u)?)),
                    }
                }
                QExprKind::RecordLit(items)
            }
            4 => {
                let nc = u.int_in_range(0..=3)?;
                let mut clauses = Vec::with_capacity(nc);
                for _ in 0..nc {
                    clauses.push(match u.int_in_range(0..=3)? {
                        0 => RecordUpdateClause::Assign {
                            name: gen_ident(u)?,
                            value: gen_qexpr(u, d)?,
                        },
                        1 => RecordUpdateClause::Shorthand {
                            base: gen_ident(u)?,
                            field: gen_ident(u)?,
                        },
                        2 => RecordUpdateClause::Remove(gen_ident(u)?),
                        _ => RecordUpdateClause::Rename {
                            from: gen_ident(u)?,
                            to: gen_ident(u)?,
                        },
                    });
                }
                QExprKind::RecordUpdate {
                    base: Box::new(gen_qexpr(u, d)?),
                    clauses,
                }
            }
            5 => QExprKind::FieldAccess {
                base: Box::new(gen_qexpr(u, d)?),
                field: gen_ident(u)?,
            },
            6 => QExprKind::TupleAccess {
                base: Box::new(gen_qexpr(u, d)?),
                index: u.int_in_range(0..=5)?,
                index_span: z(),
            },
            7 => QExprKind::Ascribe {
                expr: Box::new(gen_qexpr(u, d)?),
                ty: gen_type_expr(u, d.min(1))?,
            },
            8 => match u.int_in_range(0..=2)? {
                0 => QExprKind::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(gen_qexpr(u, d)?),
                },
                1 => QExprKind::Unary {
                    op: UnOp::Not,
                    expr: Box::new(gen_qexpr(u, d)?),
                },
                _ => QExprKind::Deref(Box::new(gen_qexpr(u, d)?)),
            },
            9 => QExprKind::Binary {
                op: *u.choose(Q_BIN_OPS)?,
                left: Box::new(gen_qexpr(u, d)?),
                right: Box::new(gen_qexpr(u, d)?),
            },
            10 => {
                let rhs = if u.arbitrary()? {
                    let n = u.int_in_range(0..=3)?;
                    QInRhs::List((0..n).map(|_| gen_qexpr(u, d)).collect::<Result<_>>()?)
                } else {
                    let ns = u.int_in_range(0..=2)?;
                    let mut steps = Vec::with_capacity(ns);
                    for _ in 0..ns {
                        if u.arbitrary()? {
                            steps.push(QPathStep::Field(gen_ident(u)?));
                        } else {
                            steps.push(QPathStep::TupleIndex(u.int_in_range(0..=4)?, z()));
                        }
                    }
                    QInRhs::Path {
                        base: gen_ident(u)?,
                        steps,
                    }
                };
                QExprKind::In {
                    expr: Box::new(gen_qexpr(u, d)?),
                    rhs,
                }
            }
            _ => QExprKind::If {
                cond: Box::new(gen_qexpr(u, d)?),
                then_expr: Box::new(gen_qexpr(u, d)?),
                else_expr: Box::new(gen_qexpr(u, d)?),
            },
        }
    };
    Ok(QExpr { kind, span: z() })
}

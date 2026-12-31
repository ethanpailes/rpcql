use proptest::prelude::*;
use rpcql_compiler::ast::*;
use rpcql_compiler::{lexer, parser, pretty};
use rpcql_core::{BinOp, Literal, SortDir, Span, Spanned, UnOp, UnknownsOrder};

fn z() -> Span {
    Span::default()
}

fn arb_ident() -> impl Strategy<Value = Ident> {
    prop::sample::select(vec![
        "a", "b", "c", "x", "y", "foo", "bar", "id", "name", "is", "not", "asc", "desc", "users",
        "orders", "Foo", "Bar", "Mode", "Opt",
    ])
    .prop_map(|s| Spanned::new(s.to_string(), z()))
}

fn arb_rel_op_name() -> impl Strategy<Value = Ident> {
    prop::sample::select(vec![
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
    ])
    .prop_map(|s| Spanned::new(s.to_string(), z()))
}

fn arb_type_path(allow_member: bool) -> BoxedStrategy<TypePath> {
    if allow_member {
        prop::collection::vec(arb_ident(), 1..=3)
            .prop_map(|segments| TypePath { segments })
            .boxed()
    } else {
        arb_ident()
            .prop_map(TypePath::single)
            .boxed()
    }
}

fn arb_doc() -> impl Strategy<Value = Option<String>> {
    prop::option::of(
        prop::collection::vec(
            prop::sample::select(vec!["", "Doc line.", "/slash", "/// triple", "abc 123"]),
            1..=3,
        )
        .prop_map(|ls| ls.join("\n")),
    )
}

fn arb_string() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec!['a', 'z', ' ', '"', '\\', '\n', '\r', '\t', '\0', 'é', '\x07']),
        0..=10,
    )
    .prop_map(|cs| cs.into_iter().collect())
}

fn arb_float(allow_neg: bool) -> BoxedStrategy<f64> {
    (0u32..=1000, 0u32..=999, any::<bool>())
        .prop_map(move |(w, f, neg)| {
            let mut v = w as f64 + (f as f64 / 1000.0);
            if allow_neg && neg && v > 0.0 {
                v = -v;
            }
            v
        })
        .boxed()
}

fn arb_expr_lit(allow_unit: bool) -> BoxedStrategy<Literal> {
    let base = prop_oneof![
        (0i64..=100_000).prop_map(Literal::Int),
        arb_float(false).prop_map(Literal::Float),
        arb_string().prop_map(Literal::String),
        any::<bool>().prop_map(Literal::Bool),
        Just(Literal::Unknown),
    ];
    if allow_unit {
        prop_oneof![base, Just(Literal::Unit)].boxed()
    } else {
        base.boxed()
    }
}

fn arb_pat_lit() -> BoxedStrategy<Literal> {
    prop_oneof![
        (-100_000i64..=100_000).prop_map(Literal::Int),
        arb_float(true).prop_map(Literal::Float),
        arb_string().prop_map(Literal::String),
        any::<bool>().prop_map(Literal::Bool),
        Just(Literal::Unknown),
        Just(Literal::Unit),
    ]
    .boxed()
}

fn arb_binop(include_in: bool) -> BoxedStrategy<BinOp> {
    let mut ops = vec![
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
    if include_in {
        ops.push(BinOp::In);
    }
    prop::sample::select(ops).boxed()
}

fn arb_unop() -> impl Strategy<Value = UnOp> {
    prop_oneof![Just(UnOp::Neg), Just(UnOp::Not)]
}

fn arb_irref_pat() -> BoxedStrategy<Pattern> {
    let leaf = prop_oneof![
        Just(Pattern {
            kind: PatternKind::Wildcard,
            span: z()
        }),
        Just(Pattern {
            kind: PatternKind::Literal(Literal::Unit),
            span: z()
        }),
        arb_ident().prop_map(|i| Pattern {
            kind: PatternKind::Binding(i),
            span: z()
        }),
    ];
    leaf.prop_recursive(3, 16, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 1..=3).prop_map(|es| Pattern {
                kind: PatternKind::Tuple(es),
                span: z()
            }),
            (
                arb_type_path(false),
                prop::collection::vec((arb_ident(), prop::option::of(inner)), 0..=2),
                any::<bool>(),
            )
                .prop_map(|(path, fs, rest)| Pattern {
                    kind: PatternKind::StructOrVariant {
                        path,
                        fields: fs
                            .into_iter()
                            .map(|(name, pattern)| StructPatternField {
                                name,
                                pattern,
                                span: z(),
                            })
                            .collect(),
                        rest,
                    },
                    span: z(),
                }),
        ]
    })
    .boxed()
}

fn arb_match_pat() -> BoxedStrategy<Pattern> {
    let leaf = prop_oneof![
        Just(Pattern {
            kind: PatternKind::Wildcard,
            span: z()
        }),
        arb_ident().prop_map(|i| Pattern {
            kind: PatternKind::Binding(i),
            span: z()
        }),
        arb_pat_lit().prop_map(|l| Pattern {
            kind: PatternKind::Literal(l),
            span: z()
        }),
        prop::collection::vec(arb_ident(), 2..=3).prop_map(|segments| Pattern {
            kind: PatternKind::UnitVariant(TypePath { segments }),
            span: z()
        }),
    ];
    let single = leaf
        .prop_recursive(3, 20, 3, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 1..=3).prop_map(|es| Pattern {
                    kind: PatternKind::Tuple(es),
                    span: z()
                }),
                (
                    prop::collection::vec(arb_ident(), 2..=3),
                    prop::collection::vec(inner.clone(), 0..=2)
                )
                    .prop_map(|(segments, elems)| Pattern {
                        kind: PatternKind::TupleVariant {
                            path: TypePath { segments },
                            elems,
                        },
                        span: z(),
                    }),
                (
                    arb_type_path(true),
                    prop::collection::vec((arb_ident(), prop::option::of(inner)), 0..=2),
                    any::<bool>(),
                )
                    .prop_map(|(path, fs, rest)| Pattern {
                        kind: PatternKind::StructOrVariant {
                            path,
                            fields: fs
                                .into_iter()
                                .map(|(name, pattern)| StructPatternField {
                                    name,
                                    pattern,
                                    span: z(),
                                })
                                .collect(),
                            rest,
                        },
                        span: z(),
                    }),
            ]
        })
        .boxed();
    prop_oneof![
        3 => single.clone(),
        1 => prop::collection::vec(single, 2..=3).prop_map(|alts| Pattern {
            kind: PatternKind::Or(alts),
            span: z()
        }),
    ]
    .boxed()
}

fn arb_type_expr() -> BoxedStrategy<TypeExpr> {
    let leaf = prop_oneof![
        Just(TypeExpr {
            kind: TypeExprKind::Unit,
            span: z()
        }),
        arb_type_path(true).prop_map(|path| TypeExpr {
            kind: TypeExprKind::Named { path, args: vec![] },
            span: z()
        }),
    ];
    leaf.prop_recursive(3, 20, 3, |inner| {
        let clause = prop_oneof![
            (arb_ident(), inner.clone()).prop_map(|(name, ty)| RecordTypeClause::Assign { name, ty }),
            arb_ident().prop_map(RecordTypeClause::Remove),
            (arb_ident(), arb_ident()).prop_map(|(from, to)| RecordTypeClause::Rename { from, to }),
        ];
        prop_oneof![
            (arb_type_path(true), prop::collection::vec(inner.clone(), 0..=2)).prop_map(|(path, args)| {
                TypeExpr {
                    kind: TypeExprKind::Named { path, args },
                    span: z(),
                }
            }),
            arb_ident().prop_map(|name| TypeExpr {
                kind: TypeExprKind::Typeof(Box::new(Expr {
                    kind: ExprKind::Path(TypePath::single(name)),
                    span: z()
                })),
                span: z()
            }),
            prop::collection::vec((arb_ident(), inner.clone()), 0..=3).prop_map(|fs| TypeExpr {
                kind: TypeExprKind::Record(fs),
                span: z()
            }),
            (inner.clone(), prop::collection::vec(clause, 0..=3)).prop_map(|(base, clauses)| {
                TypeExpr {
                    kind: TypeExprKind::RecordUpdate {
                        base: Box::new(base),
                        clauses,
                    },
                    span: z(),
                }
            }),
            prop::collection::vec(inner.clone(), 1..=3).prop_map(|ts| TypeExpr {
                kind: TypeExprKind::Tuple(ts),
                span: z()
            }),
            inner.clone().prop_map(|t| TypeExpr {
                kind: TypeExprKind::Rel(Box::new(t)),
                span: z()
            }),
            inner.clone().prop_map(|t| TypeExpr {
                kind: TypeExprKind::Ptr(Box::new(t)),
                span: z()
            }),
            (prop::collection::vec(inner.clone(), 0..=2), inner.clone()).prop_map(
                |(params, ret)| TypeExpr {
                    kind: TypeExprKind::Fn {
                        params,
                        ret: Box::new(ret),
                    },
                    span: z(),
                }
            ),
            (inner.clone(), inner).prop_map(|(param, ret)| TypeExpr {
                kind: TypeExprKind::Callback {
                    param: Box::new(param),
                    ret: Box::new(ret),
                },
                span: z(),
            }),
        ]
    })
    .boxed()
}

fn arb_qexpr() -> BoxedStrategy<QExpr> {
    let leaf = prop_oneof![
        arb_expr_lit(false).prop_map(|l| QExpr {
            kind: QExprKind::Literal(l),
            span: z()
        }),
        arb_ident().prop_map(|i| QExpr {
            kind: QExprKind::Ident(i),
            span: z()
        }),
    ];
    leaf.prop_recursive(3, 24, 3, |inner| {
        let rec_item = prop_oneof![
            (arb_ident(), inner.clone()).prop_map(|(name, value)| RecordLitItem::Assign { name, value }),
            (arb_ident(), arb_ident()).prop_map(|(base, field)| RecordLitItem::Shorthand { base, field }),
        ];
        let upd_clause = prop_oneof![
            (arb_ident(), inner.clone()).prop_map(|(name, value)| RecordUpdateClause::Assign { name, value }),
            (arb_ident(), arb_ident()).prop_map(|(base, field)| RecordUpdateClause::Shorthand { base, field }),
            arb_ident().prop_map(RecordUpdateClause::Remove),
            (arb_ident(), arb_ident()).prop_map(|(from, to)| RecordUpdateClause::Rename { from, to }),
        ];
        let in_rhs = prop_oneof![
            prop::collection::vec(inner.clone(), 0..=3).prop_map(QInRhs::List),
            (
                arb_ident(),
                prop::collection::vec(
                    prop_oneof![
                        arb_ident().prop_map(QPathStep::Field),
                        (0usize..=4).prop_map(|i| QPathStep::TupleIndex(i, z())),
                    ],
                    0..=2
                )
            )
                .prop_map(|(base, steps)| QInRhs::Path { base, steps }),
        ];
        prop_oneof![
            (arb_ident(), prop::collection::vec(inner.clone(), 0..=3)).prop_map(|(name, args)| {
                QExpr {
                    kind: QExprKind::Call { name, args },
                    span: z(),
                }
            }),
            prop::collection::vec(rec_item, 0..=3).prop_map(|items| QExpr {
                kind: QExprKind::RecordLit(items),
                span: z()
            }),
            (inner.clone(), prop::collection::vec(upd_clause, 0..=3)).prop_map(
                |(base, clauses)| QExpr {
                    kind: QExprKind::RecordUpdate {
                        base: Box::new(base),
                        clauses,
                    },
                    span: z(),
                }
            ),
            (inner.clone(), arb_ident()).prop_map(|(base, field)| QExpr {
                kind: QExprKind::FieldAccess {
                    base: Box::new(base),
                    field,
                },
                span: z(),
            }),
            (inner.clone(), 0usize..=4).prop_map(|(base, index)| QExpr {
                kind: QExprKind::TupleAccess {
                    base: Box::new(base),
                    index,
                    index_span: z(),
                },
                span: z(),
            }),
            (inner.clone(), arb_type_expr()).prop_map(|(expr, ty)| QExpr {
                kind: QExprKind::Ascribe {
                    expr: Box::new(expr),
                    ty,
                },
                span: z(),
            }),
            (arb_unop(), inner.clone()).prop_map(|(op, expr)| QExpr {
                kind: QExprKind::Unary {
                    op,
                    expr: Box::new(expr),
                },
                span: z(),
            }),
            (arb_binop(false), inner.clone(), inner.clone()).prop_map(|(op, left, right)| QExpr {
                kind: QExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span: z(),
            }),
            (inner.clone(), in_rhs).prop_map(|(expr, rhs)| QExpr {
                kind: QExprKind::In {
                    expr: Box::new(expr),
                    rhs,
                },
                span: z(),
            }),
            (inner.clone(), inner.clone(), inner).prop_map(|(c, t, e)| QExpr {
                kind: QExprKind::If {
                    cond: Box::new(c),
                    then_expr: Box::new(t),
                    else_expr: Box::new(e),
                },
                span: z(),
            }),
        ]
    })
    .boxed()
}

fn arb_cb() -> BoxedStrategy<QueryCallback> {
    (arb_irref_pat(), prop::option::of(arb_type_expr()), arb_qexpr())
        .prop_map(|(pattern, ty, body)| QueryCallback {
            pattern,
            ty,
            body: Box::new(body),
            span: z(),
        })
        .boxed()
}

fn arb_import() -> impl Strategy<Value = ImportDecl> {
    prop_oneof![
        arb_ident().prop_map(|name| ImportDecl::Table { name, span: z() }),
        Just(ImportDecl::SchemaWildcard { span: z() }),
        (arb_type_path(true), prop::option::of(arb_ident())).prop_map(|(path, alias)| {
            ImportDecl::ModuleOrSymbol {
                path,
                alias,
                span: z(),
            }
        }),
    ]
}

fn arb_expr(depth: usize) -> BoxedStrategy<Expr> {
    let leaf = prop_oneof![
        arb_expr_lit(true).prop_map(|l| Expr {
            kind: ExprKind::Literal(l),
            span: z()
        }),
        arb_type_path(true).prop_map(|p| Expr {
            kind: ExprKind::Path(p),
            span: z()
        }),
    ];
    if depth == 0 {
        return leaf.boxed();
    }
    let d = depth - 1;
    prop_oneof![
        leaf,
        (
            arb_type_path(true),
            prop::collection::vec((arb_ident(), prop::option::of(arb_expr(d))), 0..=2)
        )
            .prop_map(|(path, fs)| Expr {
                kind: ExprKind::StructLit {
                    path,
                    fields: fs
                        .into_iter()
                        .map(|(name, value)| StructLitField {
                            name,
                            value,
                            span: z(),
                        })
                        .collect(),
                },
                span: z(),
            }),
        prop::collection::vec(arb_expr(d), 0..=3).prop_map(|es| Expr {
            kind: ExprKind::ListLit(es),
            span: z()
        }),
        prop::collection::vec(arb_expr(d), 1..=3).prop_map(|es| Expr {
            kind: ExprKind::TupleLit(es),
            span: z()
        }),
        (arb_expr(d), arb_type_expr()).prop_map(|(expr, ty)| Expr {
            kind: ExprKind::Ascribe {
                expr: Box::new(expr),
                ty,
            },
            span: z(),
        }),
        (arb_expr(d), arb_ident()).prop_map(|(base, field)| Expr {
            kind: ExprKind::FieldAccess {
                base: Box::new(base),
                field,
            },
            span: z(),
        }),
        (arb_expr(d), 0usize..=4).prop_map(|(base, index)| Expr {
            kind: ExprKind::TupleAccess {
                base: Box::new(base),
                index,
                index_span: z(),
            },
            span: z(),
        }),
        (arb_expr(d), prop::collection::vec(arb_expr(d), 0..=2)).prop_map(|(callee, args)| Expr {
            kind: ExprKind::Call {
                callee: Box::new(callee),
                args,
            },
            span: z(),
        }),
        (arb_expr(d), arb_rel_op(d)).prop_map(|(base, op)| Expr {
            kind: ExprKind::RelOp {
                base: Box::new(base),
                op,
            },
            span: z(),
        }),
        (arb_unop(), arb_expr(d)).prop_map(|(op, expr)| Expr {
            kind: ExprKind::Unary {
                op,
                expr: Box::new(expr),
            },
            span: z(),
        }),
        arb_expr(d).prop_map(|expr| Expr {
            kind: ExprKind::AddrOf(Box::new(expr)),
            span: z(),
        }),
        arb_expr(d).prop_map(|expr| Expr {
            kind: ExprKind::Deref(Box::new(expr)),
            span: z(),
        }),
        (arb_binop(true), arb_expr(d), arb_expr(d)).prop_map(|(op, left, right)| Expr {
            kind: ExprKind::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            },
            span: z(),
        }),
        (
            prop::collection::vec((arb_irref_pat(), prop::option::of(arb_type_expr())), 0..=2),
            prop_oneof![
                (arb_type_expr(), arb_block(d)).prop_map(|(rt, b)| (
                    Some(rt),
                    Expr {
                        kind: ExprKind::Block(b),
                        span: z()
                    }
                )),
                arb_expr(d).prop_map(|e| (None, e)),
            ],
        )
            .prop_map(|(ps, (ret_type, body))| Expr {
                kind: ExprKind::ScriptLambda {
                    params: ps
                        .into_iter()
                        .map(|(pattern, ty)| LambdaParam {
                            pattern,
                            ty,
                            span: z(),
                        })
                        .collect(),
                    ret_type,
                    body: Box::new(body),
                },
                span: z(),
            }),
        arb_cb().prop_map(|cb| Expr {
            kind: ExprKind::QueryCallback(cb),
            span: z()
        }),
        arb_block(d).prop_map(|b| Expr {
            kind: ExprKind::Block(b),
            span: z()
        }),
        (
            arb_expr(d),
            arb_block(d),
            prop::option::of(arb_block(d).prop_map(|b| Box::new(Expr {
                kind: ExprKind::Block(b),
                span: z()
            })))
        )
            .prop_map(|(cond, then_block, else_expr)| Expr {
                kind: ExprKind::If {
                    cond: Box::new(cond),
                    then_block,
                    else_expr,
                },
                span: z(),
            }),
        (
            arb_match_pat(),
            arb_expr(d),
            arb_block(d),
            prop::option::of(arb_block(d).prop_map(|b| Box::new(Expr {
                kind: ExprKind::Block(b),
                span: z()
            })))
        )
            .prop_map(|(pattern, value, then_block, else_expr)| Expr {
                kind: ExprKind::IfLet {
                    pattern,
                    value: Box::new(value),
                    then_block,
                    else_expr,
                },
                span: z(),
            }),
        (
            arb_expr(d),
            prop::collection::vec(
                (arb_match_pat(), prop::option::of(arb_expr(d)), arb_expr(d)),
                0..=3
            )
        )
            .prop_map(|(scrutinee, arms)| Expr {
                kind: ExprKind::Match {
                    scrutinee: Box::new(scrutinee),
                    arms: arms
                        .into_iter()
                        .map(|(pattern, guard, body)| MatchArm {
                            pattern,
                            guard,
                            body,
                            span: z(),
                        })
                        .collect(),
                },
                span: z(),
            }),
        (arb_expr(d), arb_block(d)).prop_map(|(cond, body)| Expr {
            kind: ExprKind::While {
                cond: Box::new(cond),
                body,
            },
            span: z(),
        }),
        (arb_irref_pat(), arb_expr(d), arb_block(d)).prop_map(|(pattern, iter, body)| Expr {
            kind: ExprKind::For {
                pattern,
                iter: Box::new(iter),
                body,
            },
            span: z(),
        }),
    ]
    .boxed()
}

fn arb_rel_op(depth: usize) -> BoxedStrategy<RelOpCall> {
    let sort_key = (
        arb_ident(),
        prop_oneof![Just(SortDir::Asc), Just(SortDir::Desc)],
        prop_oneof![Just(UnknownsOrder::First), Just(UnknownsOrder::Last)],
    )
        .prop_map(|(field, dir, unknowns)| SortKey {
            field,
            dir,
            unknowns,
            span: z(),
        })
        .boxed();
    prop_oneof![
        (prop::collection::vec(arb_ident(), 1..=2), arb_cb()).prop_map(|(keys, proj)| {
            RelOpCall::GroupBy {
                keys,
                proj,
                span: z(),
            }
        }),
        arb_cb().prop_map(|proj| RelOpCall::Aggregate { proj, span: z() }),
        (
            prop::collection::vec(arb_ident(), 0..=2),
            prop::collection::vec(sort_key.clone(), 0..=2),
            prop::option::of((
                prop_oneof![
                    Just(rpcql_core::WindowFrameMode::Rows),
                    Just(rpcql_core::WindowFrameMode::Range),
                ],
                prop_oneof![
                    Just(rpcql_core::WindowFrameBound::UnboundedPreceding),
                    (1u64..=10).prop_map(rpcql_core::WindowFrameBound::Preceding),
                    Just(rpcql_core::WindowFrameBound::CurrentRow),
                    (1u64..=10).prop_map(rpcql_core::WindowFrameBound::Following),
                ],
                prop_oneof![
                    (1u64..=10).prop_map(rpcql_core::WindowFrameBound::Preceding),
                    Just(rpcql_core::WindowFrameBound::CurrentRow),
                    (1u64..=10).prop_map(rpcql_core::WindowFrameBound::Following),
                    Just(rpcql_core::WindowFrameBound::UnboundedFollowing),
                ],
            )),
            arb_cb(),
        )
            .prop_map(|(partition_by, order_by, frame, proj)| RelOpCall::Window {
                partition_by,
                order_by,
                frame: frame.map(|(mode, start, end)| {
                    rpcql_core::Spanned::new(rpcql_core::WindowFrame { mode, start, end }, z())
                }),
                proj,
                span: z(),
            }),
        prop::collection::vec(sort_key, 1..=2).prop_map(|keys| RelOpCall::Sort { keys, span: z() }),
        (
            prop::collection::vec(arb_ident(), 0..=2),
            prop::option::of(arb_expr(depth)),
        )
            .prop_map(|(target, updater)| RelOpCall::OnConflict {
                target,
                updater: updater.map(Box::new),
                span: z(),
            }),
        (arb_rel_op_name(), prop::collection::vec(arb_expr(depth), 0..=2)).prop_map(
            |(name, args)| RelOpCall::Named {
                name,
                args,
                span: z(),
            }
        ),
    ]
    .boxed()
}

fn arb_stmt(depth: usize) -> BoxedStrategy<Stmt> {
    prop_oneof![
        Just(Stmt::Empty(z())),
        arb_import().prop_map(Stmt::Import),
        (
            arb_irref_pat(),
            prop::option::of(arb_type_expr()),
            arb_expr(depth),
            any::<bool>()
        )
            .prop_map(|(pattern, ty, value, mutable)| Stmt::Let {
                pattern,
                ty,
                value,
                mutable,
                span: z(),
            }),
        (
            arb_match_pat(),
            prop::option::of(arb_type_expr()),
            arb_expr(depth),
            arb_block(depth)
        )
            .prop_map(|(pattern, ty, value, else_block)| Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                span: z(),
            }),
        (
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            any::<bool>(),
            arb_expr(depth)
        )
            .prop_map(|(base, fields, deref, value)| {
                let mut target = LValue::Local(base);
                if deref {
                    target = LValue::Deref(Box::new(target));
                }
                for f in fields {
                    target = LValue::Field {
                        base: Box::new(target),
                        field: f,
                    };
                }
                Stmt::Assign {
                    target,
                    value,
                    span: z(),
                }
            }),
        prop::option::of(arb_expr(depth)).prop_map(|value| Stmt::Return { value, span: z() }),
        Just(Stmt::Break(z())),
        Just(Stmt::Continue(z())),
        (arb_expr(depth), any::<bool>()).prop_map(|(expr, hs)| {
            let has_semi = if expr.is_block_like() { hs } else { true };
            Stmt::Expr {
                expr,
                has_semi,
                span: z(),
            }
        }),
    ]
    .boxed()
}

fn arb_block(depth: usize) -> BoxedStrategy<Block> {
    if depth == 0 {
        return prop::option::of(arb_expr(0))
            .prop_map(|tail| Block {
                stmts: vec![],
                tail: tail.map(Box::new),
                span: z(),
            })
            .boxed();
    }
    (
        prop::collection::vec(arb_stmt(depth - 1), 0..=3),
        prop::option::of(arb_expr(depth)),
    )
        .prop_map(|(mut stmts, tail)| {
            // `while 0 {}` followed by `;` parses as a single `has_semi: true` statement.
            let mut i = 1;
            while i < stmts.len() {
                if matches!(stmts[i], Stmt::Empty(_))
                    && matches!(stmts[i - 1], Stmt::Expr { has_semi: false, .. })
                {
                    stmts[i] = Stmt::Break(z());
                }
                i += 1;
            }
            if tail.is_none() {
                if let Some(Stmt::Expr { has_semi, .. }) = stmts.last_mut() {
                    *has_semi = true;
                }
            }
            Block {
                stmts,
                tail: tail.map(Box::new),
                span: z(),
            }
        })
        .boxed()
}

fn arb_struct_field() -> impl Strategy<Value = StructField> {
    (arb_doc(), arb_ident(), arb_type_expr()).prop_map(|(doc, name, ty)| StructField {
        doc,
        name,
        ty,
        span: z(),
    })
}

fn arb_param() -> impl Strategy<Value = Param> {
    (arb_irref_pat(), arb_type_expr()).prop_map(|(pattern, ty)| Param {
        pattern,
        ty,
        span: z(),
    })
}

fn arb_item() -> BoxedStrategy<Item> {
    let variant = (
        arb_doc(),
        arb_ident(),
        prop_oneof![
            Just(EnumVariantKind::Unit),
            prop::collection::vec(arb_type_expr(), 0..=2).prop_map(EnumVariantKind::Tuple),
            prop::collection::vec(arb_struct_field(), 0..=2).prop_map(EnumVariantKind::Struct),
        ],
    )
        .prop_map(|(doc, name, kind)| EnumVariant {
            doc,
            name,
            kind,
            span: z(),
        });

    prop_oneof![
        arb_import().prop_map(Item::Import),
        (
            arb_doc(),
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            arb_type_expr()
        )
            .prop_map(|(doc, name, type_params, ty)| Item::TypeAlias(TypeAliasDecl {
                doc,
                name,
                type_params,
                ty,
                span: z(),
            })),
        (
            arb_doc(),
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            prop::collection::vec(arb_struct_field(), 0..=3)
        )
            .prop_map(|(doc, name, type_params, fields)| Item::Struct(StructDecl {
                doc,
                name,
                type_params,
                fields,
                span: z(),
            })),
        (
            arb_doc(),
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            prop::collection::vec(variant, 0..=3)
        )
            .prop_map(|(doc, name, type_params, variants)| Item::Enum(EnumDecl {
                doc,
                name,
                type_params,
                variants,
                span: z(),
            })),
        (
            arb_doc(),
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            prop::collection::vec(arb_param(), 0..=2),
            prop::option::of(arb_type_expr()),
            arb_block(2),
        )
            .prop_map(|(doc, name, type_params, params, ret_type, body)| {
                Item::Fn(FnDecl {
                    doc,
                    name,
                    type_params,
                    params,
                    ret_type,
                    body,
                    span: z(),
                })
            }),
        (
            arb_doc(),
            arb_ident(),
            prop::collection::vec(arb_ident(), 0..=2),
            prop::collection::vec(arb_param(), 0..=2),
            prop::option::of(arb_type_expr()),
            arb_block(2),
        )
            .prop_map(|(doc, name, type_params, params, ret_type, body)| {
                Item::Query(QueryDecl {
                    doc,
                    name,
                    type_params,
                    params,
                    ret_type,
                    body,
                    span: z(),
                })
            }),
    ]
    .boxed()
}

fn arb_program() -> impl Strategy<Value = Program> {
    prop::collection::vec(arb_item(), 0..=4).prop_map(|items| Program { items })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn ast_pretty_parse_roundtrip(program in arb_program()) {
        let rendered = pretty::pretty_program(&program);
        let tokens = lexer::lex(&rendered)
            .unwrap_or_else(|e| panic!("lex failed on:\n{rendered}\nerrors: {e:?}"));
        let reparsed = parser::parse(tokens)
            .unwrap_or_else(|e| panic!("parse failed on:\n{rendered}\nerrors: {e:?}"));
        prop_assert_eq!(
            pretty::strip_spans(&reparsed),
            pretty::strip_spans(&program),
            "round-trip mismatch for:\n{}",
            rendered
        );
    }
}

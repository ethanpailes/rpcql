use rpcql_compiler::{compile, compile_for_tests, NoopModuleLoader};
use rpcql_core::{
    BinOp, Catalog, Literal, MockDialect, ModPlanKind, OnConflictAction, ParamValue, RelGraph,
    RelNodeKind, RowCardinality, RowId, RowLock, RowLockMode, RowLockWait, ScalarIr,
    ScalarIrKind, TableSchema, Type,
};
use rpcql_interp::{
    format_value, Budgets, EnumPayload, EnumTemplatePayload, EvalModOutput, EvalOutput,
    Interpreter, MockRuntime, MockScalar, ResultTemplate, RuntimeError, TestDbHost, Value,
};
use std::collections::{BTreeMap, BTreeSet};

fn test_catalog() -> Catalog {
    let mut cat = Catalog::new();
    cat.add_table(TableSchema::new(
        "users",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("user_id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
            ("active".to_string(), Type::bool()),
            ("age".to_string(), Type::maybe(Type::int())),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "orders",
        BTreeMap::from([
            ("order_id".to_string(), Type::int()),
            ("user_id".to_string(), Type::int()),
            ("amount".to_string(), Type::int()),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "tags",
        BTreeMap::from([
            ("tag_id".to_string(), Type::int()),
            ("label".to_string(), Type::scalar("string")),
        ]),
    ));
    let mut opt = TableSchema::new(
        "notes",
        BTreeMap::from([
            ("note_id".to_string(), Type::int()),
            ("body".to_string(), Type::maybe(Type::scalar("string"))),
        ]),
    );
    opt.defaults = BTreeSet::from(["note_id".to_string()]);
    cat.add_table(opt);
    cat
}

fn compile_mod(src: &str) -> rpcql_core::CompiledModule {
    compile(src, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| {
            panic!(
                "compile failed:\n{}",
                e.iter()
                    .map(|d| d.format(src))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .module
}

fn run_query(src: &str, name: &str, args: Vec<Value<MockScalar>>) -> EvalOutput<MockScalar> {
    let m = compile_mod(src);
    let interp = Interpreter::new(&m, &MockRuntime);
    let out = interp
        .eval_query(name, args)
        .unwrap_or_else(|e| panic!("eval_query `{name}` failed: {e}"));
    assert_graph_pure(&out.graph);
    out
}

fn run_modify(src: &str, name: &str, args: Vec<Value<MockScalar>>) -> EvalModOutput<MockScalar> {
    let m = compile_mod(src);
    let interp = Interpreter::new(&m, &MockRuntime);
    let out = interp
        .eval_modify(name, args)
        .unwrap_or_else(|e| panic!("eval_modify `{name}` failed: {e}"));
    assert_mod_pure(&out.plan);
    out
}

fn assert_mod_pure(plan: &rpcql_core::ModPlan) {
    match &plan.kind {
        ModPlanKind::InsertValues {
            values,
            on_conflict,
            ..
        } => {
            values.iter().for_each(assert_scalar_pure);
            if let Some(oc) = on_conflict {
                if let OnConflictAction::DoUpdate { assignments, .. } = &oc.action {
                    assignments.iter().for_each(|(_, s)| assert_scalar_pure(s));
                }
            }
        }
        ModPlanKind::InsertMany {
            rows, on_conflict, ..
        } => {
            for r in rows {
                r.iter().for_each(assert_scalar_pure);
            }
            if let Some(oc) = on_conflict {
                if let OnConflictAction::DoUpdate { assignments, .. } = &oc.action {
                    assignments.iter().for_each(|(_, s)| assert_scalar_pure(s));
                }
            }
        }
        ModPlanKind::InsertRel {
            source,
            on_conflict,
            ..
        } => {
            assert_graph_pure(source);
            if let Some(oc) = on_conflict {
                if let OnConflictAction::DoUpdate { assignments, .. } = &oc.action {
                    assignments.iter().for_each(|(_, s)| assert_scalar_pure(s));
                }
            }
        }
        ModPlanKind::Update {
            predicates,
            exists_filters,
            from,
            assignments,
            ..
        } => {
            predicates.iter().for_each(|(_, p)| assert_scalar_pure(p));
            for ef in exists_filters {
                assert_graph_pure(&ef.source);
                assert_scalar_pure(&ef.pred);
            }
            if let Some(f) = from {
                assert_graph_pure(&f.source);
                assert_scalar_pure(&f.pred);
            }
            assignments.iter().for_each(|(_, s)| assert_scalar_pure(s));
        }
        ModPlanKind::Delete {
            predicates,
            exists_filters,
        } => {
            predicates.iter().for_each(|(_, p)| assert_scalar_pure(p));
            for ef in exists_filters {
                assert_graph_pure(&ef.source);
                assert_scalar_pure(&ef.pred);
            }
        }
    }
    if let Some(ret) = &plan.returning {
        assert_scalar_pure(&ret.proj);
    }
}

fn assert_graph_pure(graph: &RelGraph) {
    for node in &graph.nodes {
        match &node.kind {
            RelNodeKind::Filter { pred, .. } => assert_scalar_pure(pred),
            RelNodeKind::Map { proj, .. }
            | RelNodeKind::GroupBy { proj, .. }
            | RelNodeKind::Aggregate { proj, .. }
            | RelNodeKind::Window { proj, .. } => assert_scalar_pure(proj),
            RelNodeKind::Join { pred, proj, .. } => {
                if let Some(p) = pred {
                    assert_scalar_pure(p);
                }
                if let Some(p) = proj {
                    assert_scalar_pure(p);
                }
            }
            _ => {}
        }
    }
}

fn assert_scalar_pure(s: &ScalarIr) {
    match &s.kind {
        ScalarIrKind::Capture(_)
        | ScalarIrKind::InCapture { .. }
        | ScalarIrKind::CallbackCall { .. } => {
            panic!("un-eliminated staging node leaked into IR: {s:?}");
        }
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => assert_scalar_pure(expr),
        ScalarIrKind::Binary { left, right, .. } => {
            assert_scalar_pure(left);
            assert_scalar_pure(right);
        }
        ScalarIrKind::InList { expr, items } => {
            assert_scalar_pure(expr);
            items.iter().for_each(assert_scalar_pure);
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            assert_scalar_pure(cond);
            assert_scalar_pure(then_expr);
            assert_scalar_pure(else_expr);
        }
        ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
            args.iter().for_each(assert_scalar_pure);
        }
        ScalarIrKind::Agg { arg: Some(a), .. } => assert_scalar_pure(a),
        ScalarIrKind::RecordLit(fs) => fs.iter().for_each(|(_, e)| assert_scalar_pure(e)),
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            assert_scalar_pure(base);
            assigns.iter().for_each(|(_, e)| assert_scalar_pure(e));
        }
        ScalarIrKind::Literal(_)
        | ScalarIrKind::Col { .. }
        | ScalarIrKind::Row(_)
        | ScalarIrKind::Param(_)
        | ScalarIrKind::Agg { arg: None, .. } => {}
    }
}

fn root_table(graph: &RelGraph) -> String {
    let mut cur = graph.root;
    loop {
        match &graph.nodes[cur.0 as usize].kind {
            RelNodeKind::Scan { table } => return table.clone(),
            RelNodeKind::Filter { input, .. }
            | RelNodeKind::Map { input, .. }
            | RelNodeKind::Limit { input, .. }
            | RelNodeKind::Offset { input, .. }
            | RelNodeKind::Sort { input, .. }
            | RelNodeKind::Distinct { input }
            | RelNodeKind::GroupBy { input, .. }
            | RelNodeKind::Aggregate { input, .. }
            | RelNodeKind::Window { input, .. } => cur = *input,
            other => panic!("unexpected node walking to scan: {other:?}"),
        }
    }
}

fn int(n: i64) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Int(n))
}

fn float_v(f: f64) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Float(f))
}

fn bool_v(b: bool) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Bool(b))
}

fn str_v(s: &str) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Str(s.to_string()))
}

fn opaque_v(ty: &str, value: &str) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Opaque {
        ty: ty.to_string(),
        value: value.to_string(),
    })
}

fn tuple(items: Vec<Value<MockScalar>>) -> Value<MockScalar> {
    Value::Tuple(items)
}

fn list(items: Vec<Value<MockScalar>>) -> Value<MockScalar> {
    Value::List(items)
}

fn collect_col_rows(s: &ScalarIr, out: &mut Vec<(RowId, String)>) {
    match &s.kind {
        ScalarIrKind::Col { row, field } => out.push((*row, field.clone())),
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => collect_col_rows(expr, out),
        ScalarIrKind::Binary { left, right, .. } => {
            collect_col_rows(left, out);
            collect_col_rows(right, out);
        }
        ScalarIrKind::InList { expr, items } => {
            collect_col_rows(expr, out);
            for it in items {
                collect_col_rows(it, out);
            }
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_col_rows(cond, out);
            collect_col_rows(then_expr, out);
            collect_col_rows(else_expr, out);
        }
        ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
            for a in args {
                collect_col_rows(a, out);
            }
        }
        ScalarIrKind::Agg { arg: Some(a), .. } => collect_col_rows(a, out),
        ScalarIrKind::RecordLit(fs) => {
            for (_, e) in fs {
                collect_col_rows(e, out);
            }
        }
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            collect_col_rows(base, out);
            for (_, e) in assigns {
                collect_col_rows(e, out);
            }
        }
        _ => {}
    }
}

// ============================================================================
// Kleene 3VL, operator lifting, coalesce, short-circuiting, eval order, `in`
// ============================================================================

#[test]
fn kleene_3vl_full_truth_tables() {
    let m = compile_mod(
        r#"
fn and3(a: Maybe<bool>, b: Maybe<bool>) -> Maybe<bool> { a && b }
fn or3(a: Maybe<bool>, b: Maybe<bool>) -> Maybe<bool> { a || b }
fn not3(a: Maybe<bool>) -> Maybe<bool> { !a }
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime);
    let t = bool_v(true);
    let f = bool_v(false);
    let u = Value::Unknown;

    let and_table = [
        (&t, &t, &t),
        (&t, &f, &f),
        (&t, &u, &u),
        (&f, &t, &f),
        (&f, &f, &f),
        (&f, &u, &f),
        (&u, &t, &u),
        (&u, &f, &f),
        (&u, &u, &u),
    ];
    for (a, b, exp) in and_table {
        assert_eq!(
            interp.eval_fn("and3", tuple(vec![a.clone(), b.clone()])),
            Ok(exp.clone()),
            "and3({a:?}, {b:?})"
        );
    }

    let or_table = [
        (&t, &t, &t),
        (&t, &f, &t),
        (&t, &u, &t),
        (&f, &t, &t),
        (&f, &f, &f),
        (&f, &u, &u),
        (&u, &t, &t),
        (&u, &f, &u),
        (&u, &u, &u),
    ];
    for (a, b, exp) in or_table {
        assert_eq!(
            interp.eval_fn("or3", tuple(vec![a.clone(), b.clone()])),
            Ok(exp.clone()),
            "or3({a:?}, {b:?})"
        );
    }

    for (a, exp) in [(&t, &f), (&f, &t), (&u, &u)] {
        assert_eq!(
            interp.eval_fn("not3", a.clone()),
            Ok(exp.clone()),
            "not3({a:?})"
        );
    }
}

#[test]
fn coalesce_maybe_lifting_and_non_short_circuit_on_unknown() {
    let m = compile_mod(
        r#"
fn coal_chain(a: Maybe<int>, b: Maybe<int>, c: int) -> int { a ?? b ?? c }
fn coal_maybe(a: Maybe<int>, b: Maybe<int>) -> Maybe<int> { a ?? b }
fn coal_concrete(a: int, b: int) -> int { a ?? b }
fn coal_unk_rhs_boom() -> int { (unknown : Maybe<int>) ?? (1 / 0) }
fn and_unk_rhs_boom() -> Maybe<bool> { (unknown : Maybe<bool>) && (1 / 0 == 0) }
fn or_unk_rhs_boom() -> Maybe<bool> { (unknown : Maybe<bool>) || (1 / 0 == 0) }
fn eq_unk(a: Maybe<int>, b: Maybe<int>) -> Maybe<bool> { a == b }
fn ne_unk(a: Maybe<int>, b: Maybe<int>) -> Maybe<bool> { a != b }
fn lt_unk(a: Maybe<int>, b: Maybe<int>) -> Maybe<bool> { a < b }
fn add_unk(a: Maybe<int>, b: Maybe<int>) -> Maybe<int> { a + b }
fn neg_unk(a: Maybe<int>) -> Maybe<int> { -a }
fn div_unk_by_zero() -> Maybe<int> { (unknown : Maybe<int>) / 0 }
fn div_unk_by_boom() -> Maybe<int> { (unknown : Maybe<int>) / (1 / 0) }
fn is_unk_plain(x: int) -> bool { is_unknown(x) }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    assert_eq!(
        i.eval_fn("coal_chain", tuple(vec![Value::Unknown, Value::Unknown, int(9)])),
        Ok(int(9))
    );
    assert_eq!(
        i.eval_fn("coal_chain", tuple(vec![Value::Unknown, int(4), int(9)])),
        Ok(int(4))
    );
    assert_eq!(
        i.eval_fn("coal_chain", tuple(vec![int(2), int(4), int(9)])),
        Ok(int(2))
    );
    assert_eq!(
        i.eval_fn("coal_maybe", tuple(vec![Value::Unknown, Value::Unknown])),
        Ok(Value::Unknown)
    );
    assert_eq!(
        i.eval_fn("coal_maybe", tuple(vec![Value::Unknown, int(8)])),
        Ok(int(8))
    );
    assert_eq!(i.eval_fn("coal_concrete", tuple(vec![int(3), int(9)])), Ok(int(3)));

    assert_eq!(i.eval_fn("coal_unk_rhs_boom", Value::Unit), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("and_unk_rhs_boom", Value::Unit), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("or_unk_rhs_boom", Value::Unit), Err(RuntimeError::DivisionByZero));

    assert_eq!(i.eval_fn("eq_unk", tuple(vec![Value::Unknown, Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("eq_unk", tuple(vec![int(1), Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("ne_unk", tuple(vec![Value::Unknown, Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("lt_unk", tuple(vec![Value::Unknown, int(1)])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("lt_unk", tuple(vec![int(1), Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("add_unk", tuple(vec![Value::Unknown, int(1)])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("add_unk", tuple(vec![int(1), Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("neg_unk", Value::Unknown), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("div_unk_by_zero", Value::Unit), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("div_unk_by_boom", Value::Unit), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("is_unk_plain", int(0)), Ok(bool_v(false)));
}

#[test]
fn short_circuit_and_left_to_right_eval_order_via_pointers() {
    let m = compile_mod(
        r#"
struct S { first: int, second: int }

fn bump(c: *int, ret: int) -> int {
    *c = *c + 1;
    *c * 10 + ret
}

fn bump_bool(c: *int, ret: bool) -> bool {
    *c = *c + 1;
    ret
}

fn test_sc(lhs: Maybe<bool>, rhs: bool) -> (int, int) {
    var c_and = 0;
    let _a = lhs && bump_bool(&c_and, rhs);
    var c_or = 0;
    let _o = lhs || bump_bool(&c_or, rhs);
    (c_and, c_or)
}

fn test_order() -> ((int, int), List<int>, (int, int)) {
    var c1 = 0;
    let tup = (bump(&c1, 1), bump(&c1, 2));
    var c2 = 0;
    let lst = [bump(&c2, 1), bump(&c2, 2), bump(&c2, 3)];
    var c3 = 0;
    // Written in reverse declaration order; fields still evaluate left-to-right.
    let s = S { second: bump(&c3, 2), first: bump(&c3, 1) };
    (tup, lst, (s.first, s.second))
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    assert_eq!(i.eval_fn("test_sc", tuple(vec![bool_v(false), bool_v(true)])), Ok(tuple(vec![int(0), int(1)])));
    assert_eq!(i.eval_fn("test_sc", tuple(vec![bool_v(true), bool_v(false)])), Ok(tuple(vec![int(1), int(0)])));
    assert_eq!(i.eval_fn("test_sc", tuple(vec![Value::Unknown, bool_v(false)])), Ok(tuple(vec![int(1), int(1)])));

    assert_eq!(
        i.eval_fn("test_order", Value::Unit),
        Ok(tuple(vec![
            tuple(vec![int(11), int(22)]),
            list(vec![int(11), int(22), int(33)]),
            tuple(vec![int(21), int(12)]),
        ]))
    );
}

#[test]
fn in_operator_empty_null_mixed_and_negated() {
    let m = compile_mod(
        r#"
fn in_plain(x: int, xs: List<int>) -> bool { x in xs }
fn in_maybe(x: Maybe<int>, xs: List<Maybe<int>>) -> Maybe<bool> { x in xs }
fn not_in_maybe(x: Maybe<int>, xs: List<Maybe<int>>) -> Maybe<bool> { !(x in xs) }
fn in_str(x: Maybe<string>, xs: List<Maybe<string>>) -> Maybe<bool> { x in xs }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    assert_eq!(i.eval_fn("in_plain", tuple(vec![int(1), list(vec![])])), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("in_plain", tuple(vec![int(2), list(vec![int(1), int(2)])])), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("in_plain", tuple(vec![int(3), list(vec![int(1), int(2)])])), Ok(bool_v(false)));

    assert_eq!(i.eval_fn("in_maybe", tuple(vec![Value::Unknown, list(vec![])])), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("in_maybe", tuple(vec![Value::Unknown, list(vec![Value::Unknown])])), Ok(Value::Unknown));
    assert_eq!(
        i.eval_fn("in_maybe", tuple(vec![Value::Unknown, list(vec![int(1), Value::Unknown])])),
        Ok(Value::Unknown)
    );
    assert_eq!(
        i.eval_fn("in_maybe", tuple(vec![int(2), list(vec![Value::Unknown, int(2), Value::Unknown])])),
        Ok(bool_v(true))
    );
    assert_eq!(
        i.eval_fn("in_maybe", tuple(vec![int(4), list(vec![int(1), Value::Unknown, int(2)])])),
        Ok(Value::Unknown)
    );

    assert_eq!(
        i.eval_fn("not_in_maybe", tuple(vec![int(4), list(vec![int(1), Value::Unknown])])),
        Ok(Value::Unknown)
    );
    assert_eq!(
        i.eval_fn("not_in_maybe", tuple(vec![int(1), list(vec![int(1), Value::Unknown])])),
        Ok(bool_v(false))
    );
    assert_eq!(
        i.eval_fn("not_in_maybe", tuple(vec![Value::Unknown, list(vec![])])),
        Ok(bool_v(true))
    );

    assert_eq!(
        i.eval_fn("in_str", tuple(vec![str_v("b"), list(vec![str_v("a"), str_v("b")])])),
        Ok(bool_v(true))
    );
    assert_eq!(
        i.eval_fn("in_str", tuple(vec![str_v("c"), list(vec![str_v("a"), Value::Unknown])])),
        Ok(Value::Unknown)
    );
}

// ============================================================================
// List operations
// ============================================================================

#[test]
fn list_ops_len_is_empty_append_concat_and_immutability() {
    let m = compile_mod(
        r#"
fn test_lists() -> (int, bool, bool, int, bool, List<int>, List<int>, List<int>, List<int>, int) {
    let empty = ([] : List<int>);
    let a = [1, 2];
    let b = [3, 4];
    let unk_list = [(unknown : Maybe<int>)];
    let c1 = concat(empty, empty);
    let c2 = concat(empty, a);
    let c3 = concat(a, empty);
    let c4 = concat(a, b);
    let _self = concat(a, a);
    let app = append(empty, 9);
    (
        len(empty),
        is_empty(empty),
        is_empty(a),
        len(unk_list),
        is_empty(unk_list),
        c1,
        c2,
        c3,
        c4,
        len(a) + len(b) + len(empty) + len(app),
    )
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("test_lists", Value::Unit),
        Ok(tuple(vec![
            int(0),
            bool_v(true),
            bool_v(false),
            int(1),
            bool_v(false),
            list(vec![]),
            list(vec![int(1), int(2)]),
            list(vec![int(1), int(2)]),
            list(vec![int(1), int(2), int(3), int(4)]),
            int(5),
        ]))
    );
}

// ============================================================================
// Integer overflow, div-by-zero, mod-by-zero, float comparisons
// ============================================================================

#[test]
fn arithmetic_overflow_div_and_mod_by_zero_and_boundaries() {
    let m = compile_mod(
        r#"
fn add(a: int, b: int) -> int { a + b }
fn sub(a: int, b: int) -> int { a - b }
fn mul(a: int, b: int) -> int { a * b }
fn div_i(a: int, b: int) -> int { a / b }
fn mod_i(a: int, b: int) -> int { a % b }
fn neg_i(a: int) -> int { -a }
fn div_f(a: float64, b: float64) -> float64 { a / b }
fn mod_f(a: float64, b: float64) -> float64 { a % b }
fn neg_f(a: float64) -> float64 { -a }
fn cmp_f(a: float64, b: float64) -> (bool, bool, bool) { (a < b, a == b, a != b) }
fn eq_f(a: float64, b: float64) -> bool { a == b }
fn ne_f(a: float64, b: float64) -> bool { a != b }
fn lt_f(a: float64, b: float64) -> bool { a < b }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    let overflow = Err(RuntimeError::HostError("integer overflow".to_string()));

    assert_eq!(i.eval_fn("add", tuple(vec![int(i64::MAX), int(1)])), overflow);
    assert_eq!(i.eval_fn("sub", tuple(vec![int(i64::MIN), int(1)])), overflow);
    assert_eq!(i.eval_fn("mul", tuple(vec![int(i64::MAX), int(2)])), overflow);
    assert_eq!(i.eval_fn("div_i", tuple(vec![int(i64::MIN), int(-1)])), overflow);
    assert_eq!(i.eval_fn("mod_i", tuple(vec![int(i64::MIN), int(-1)])), overflow);
    assert_eq!(i.eval_fn("neg_i", int(i64::MIN)), overflow);

    assert_eq!(i.eval_fn("add", tuple(vec![int(i64::MAX), int(0)])), Ok(int(i64::MAX)));
    assert_eq!(i.eval_fn("neg_i", int(i64::MAX)), Ok(int(-i64::MAX)));
    assert_eq!(i.eval_fn("mod_i", tuple(vec![int(7), int(3)])), Ok(int(1)));
    assert_eq!(i.eval_fn("mod_i", tuple(vec![int(-7), int(3)])), Ok(int(-1)));

    assert_eq!(i.eval_fn("mod_i", tuple(vec![int(10), int(0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("div_i", tuple(vec![int(0), int(0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("mod_i", tuple(vec![int(0), int(0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("div_f", tuple(vec![float_v(1.0), float_v(0.0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("div_f", tuple(vec![float_v(-1.0), float_v(0.0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("div_f", tuple(vec![float_v(0.0), float_v(0.0)])), Err(RuntimeError::DivisionByZero));
    assert_eq!(i.eval_fn("mod_f", tuple(vec![float_v(7.5), float_v(2.0)])), Ok(float_v(1.5)));
    assert_eq!(i.eval_fn("neg_f", float_v(2.5)), Ok(float_v(-2.5)));

    assert_eq!(i.eval_fn("eq_f", tuple(vec![float_v(-0.0), float_v(0.0)])), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("eq_f", tuple(vec![float_v(f64::NAN), float_v(f64::NAN)])), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("ne_f", tuple(vec![float_v(f64::NAN), float_v(f64::NAN)])), Ok(bool_v(true)));
    assert_eq!(
        i.eval_fn("lt_f", tuple(vec![float_v(f64::NAN), float_v(1.0)])),
        Err(RuntimeError::HostError("cannot compare NaN".to_string()))
    );
    assert_eq!(
        i.eval_fn("cmp_f", tuple(vec![float_v(1.0), float_v(2.0)])),
        Ok(tuple(vec![bool_v(true), bool_v(false), bool_v(true)]))
    );
}

#[test]
#[ignore = "BUG: MockRuntime::eval_binop returns Ok(Float(NaN)) for float `% 0.0` instead of Err(DivisionByZero) (rpcql-interp/src/mock.rs:95)"]
fn float_mod_by_zero_returns_division_by_zero() {
    let m = compile_mod(
        r#"
fn mod_f(a: float64, b: float64) -> float64 { a % b }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("mod_f", tuple(vec![float_v(1.0), float_v(0.0)])),
        Err(RuntimeError::DivisionByZero)
    );
    assert_eq!(
        i.eval_fn("mod_f", tuple(vec![float_v(0.0), float_v(0.0)])),
        Err(RuntimeError::DivisionByZero)
    );
}

// ============================================================================
// Limit and offset boundaries
// ============================================================================

#[test]
fn limit_and_offset_boundaries_and_dynamic_expressions() {
    let m = compile_mod(
        r#"
import schema::users;

query paged(lim: int, off: int) {
    users.map(\u -> { id: u.id }).offset(off).limit(lim)
}

query dyn_neg_lim(a: int, b: int) {
    users.map(\u -> { id: u.id }).limit(a - b)
}

query dyn_neg_off(a: int, b: int) {
    users.map(\u -> { id: u.id }).offset(a - b)
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    let zero = i.eval_query("paged", vec![int(0), int(0)]).unwrap();
    let RelNodeKind::Limit { input, count: 0 } = zero.graph.nodes[zero.graph.root.0 as usize].kind
    else {
        panic!("expected Limit(0)");
    };
    assert!(matches!(
        zero.graph.nodes[input.0 as usize].kind,
        RelNodeKind::Offset { count: 0, .. }
    ));

    let max = i.eval_query("paged", vec![int(i64::MAX), int(i64::MAX)]).unwrap();
    let expected_max = i64::MAX as u64;
    let RelNodeKind::Limit { input, count } = max.graph.nodes[max.graph.root.0 as usize].kind
    else {
        panic!("expected Limit(MAX)");
    };
    assert_eq!(count, expected_max);
    assert!(matches!(
        max.graph.nodes[input.0 as usize].kind,
        RelNodeKind::Offset { count, .. } if count == expected_max
    ));

    assert_eq!(
        i.eval_query("paged", vec![int(i64::MIN), int(0)]),
        Err(RuntimeError::NegativeLimit(i64::MIN))
    );
    assert_eq!(
        i.eval_query("paged", vec![int(0), int(i64::MIN)]),
        Err(RuntimeError::NegativeOffset(i64::MIN))
    );
    assert_eq!(
        i.eval_query("dyn_neg_lim", vec![int(2), int(5)]),
        Err(RuntimeError::NegativeLimit(-3))
    );
    assert_eq!(
        i.eval_query("dyn_neg_off", vec![int(1), int(4)]),
        Err(RuntimeError::NegativeOffset(-3))
    );
}

// ============================================================================
// Non-null arena pointers & closures
// ============================================================================

#[test]
fn pointers_nested_interior_fields_reseating_and_double_ptr() {
    let m = compile_mod(
        r#"
struct Inner { x: int, y: int }
struct Outer { inner: Inner, tag: int }

fn test_nested() -> (int, int, int, int, int, int) {
    var o = Outer { inner: Inner { x: 1, y: 2 }, tag: 3 };
    let pi = &o.inner;
    let px = &o.inner.x;
    pi.y = 20;
    *px = 10;
    let copy_inner = *pi;
    o = Outer { inner: Inner { x: 100, y: 200 }, tag: 300 };

    var a = 5;
    var b = 6;
    var p = &a;
    p = &b;
    *p = 60;

    let pp = &p;
    **pp = 600;
    *pp = &a;
    **pp = 500;

    (copy_inner.x, copy_inner.y, *px, pi.y, a, b)
}

fn test_tuple_autoderef() -> (int, string) {
    let pt = &(42, "hi");
    (pt.0, pt.1)
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("test_nested", Value::Unit),
        Ok(tuple(vec![int(10), int(20), int(100), int(200), int(500), int(600)]))
    );
    assert_eq!(
        i.eval_fn("test_tuple_autoderef", Value::Unit),
        Ok(tuple(vec![int(42), str_v("hi")]))
    );
}

#[test]
fn pointers_identity_via_distinct_paths_maybe_ptr_and_loop_cells() {
    let m = compile_mod(
        r#"
struct Pair { a: int, b: int }
struct Node { val: int, next: Maybe<*Node> }

fn test_identity() -> (bool, bool, bool, bool, Maybe<bool>, Maybe<bool>, Maybe<bool>) {
    var s = Pair { a: 1, b: 2 };
    let ps = &s;
    let same_via_deref = &ps.a == &s.a;
    let same_deref = &*ps == ps;
    let diff_ne = &s.a != &s.b;
    let anon_ne = &(1 + 1) != &2;

    var x = 1;
    let mp: Maybe<*int> = &x;
    let unk: Maybe<*int> = unknown;
    (
        same_via_deref,
        same_deref,
        diff_ne,
        anon_ne,
        mp == &x,
        unk == &x,
        unk == unk,
    )
}

fn test_loop_distinct_cells() -> (bool, int, int, int) {
    var ptrs = ([] : List<*int>);
    for v in [10, 20, 30] {
        var cell = v;
        ptrs = append(ptrs, &cell);
    }
    var sum = 0;
    for p in ptrs {
        sum = sum + *p;
    }
    var first_p = &0;
    var second_p = &0;
    var idx = 0;
    for p in ptrs {
        if idx == 0 { first_p = p; }
        if idx == 1 { second_p = p; }
        idx = idx + 1;
    }
    *first_p = 99;
    (first_p != second_p, *first_p, *second_p, sum)
}

fn test_self_cycle_and_three_cycle() -> (bool, bool, int) {
    let self_n = &Node { val: 7, next: unknown };
    self_n.next = self_n;
    let self_eq = if let n = self_n.next { n == self_n } else { false };

    let a = &Node { val: 1, next: unknown };
    let b = &Node { val: 2, next: unknown };
    let c = &Node { val: 3, next: a };
    a.next = b;
    b.next = c;
    let three_ne = a != b;

    var cur = a;
    var total = 0;
    var steps = 0;
    while steps < 4 {
        total = total + cur.val;
        if let nxt = cur.next {
            cur = nxt;
        }
        steps = steps + 1;
    }
    (self_eq, three_ne, total)
}

fn make_cycle() -> *Node {
    let a = &Node { val: 1, next: unknown };
    a.next = a;
    a
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("test_identity", Value::Unit),
        Ok(tuple(vec![
            bool_v(true),
            bool_v(true),
            bool_v(true),
            bool_v(true),
            bool_v(true),
            Value::Unknown,
            Value::Unknown,
        ]))
    );
    assert_eq!(
        i.eval_fn("test_loop_distinct_cells", Value::Unit),
        Ok(tuple(vec![bool_v(true), int(99), int(20), int(60)]))
    );
    assert_eq!(
        i.eval_fn("test_self_cycle_and_three_cycle", Value::Unit),
        Ok(tuple(vec![bool_v(true), bool_v(true), int(7)]))
    );
    let cyc = i.eval_fn("make_cycle", Value::Unit).unwrap();
    assert_eq!(format_value(&cyc), "<ptr>");
}

#[test]
fn closure_capture_by_value_vs_pointer_and_early_return() {
    let m = compile_mod(
        r#"
fn test_closures() -> (int, int, int, int) {
    var plain = 10;
    let snap_plain = fn() -> plain;
    plain = 99;

    var aliased = 20;
    let p = &aliased;
    let snap_val = fn() -> aliased;
    let snap_ptr = fn() -> *p;
    aliased = 200;

    let clamp_pos = fn(x: int) -> int {
        if x < 0 {
            return 0;
        }
        x * 2
    };
    (snap_plain(), snap_val(), snap_ptr(), clamp_pos(-5) + clamp_pos(4))
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("test_closures", Value::Unit),
        Ok(tuple(vec![int(10), int(20), int(200), int(8)]))
    );
}

#[test]
#[ignore = "BUG: call_closure inherits caller's escaped-local set instead of defining fn's, failing with InternalTypeError on `&y` (rpcql-interp/src/eval.rs:610)"]
fn closure_with_escaped_local_called_across_function_boundary() {
    let m = compile_mod(
        r#"
fn make_inc() -> fn(int) -> int {
    fn(x: int) -> int {
        var y = x;
        let p = &y;
        *p = *p + 1;
        y
    }
}

fn call_it() -> int {
    let f = make_inc();
    f(41)
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(i.eval_fn("call_it", Value::Unit), Ok(int(42)));
}

#[test]
#[ignore = "BUG: call_closure inherits caller's escaped-local set, spuriously allocating an arena cell and failing with ArenaBudgetExceeded(1) (rpcql-interp/src/eval.rs:610)"]
fn closure_without_pointers_does_not_inherit_callers_escaped_set() {
    let m = compile_mod(
        r#"
fn make_id() -> fn(int) -> int {
    fn(x: int) -> int { x }
}

fn caller() -> int {
    var local = 1;
    let _p = &local;
    let id = make_id();
    id(7) + local
}
"#,
    );
    // Only `local` in `caller` escapes; `id` takes no addresses at all.
    let i = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_arena_cells: 1,
        ..Budgets::default()
    });
    assert_eq!(i.eval_fn("caller", Value::Unit), Ok(int(8)));
}

// ============================================================================
// Callback beta-reduction, snapshotting & variable capture hygiene
// ============================================================================

#[test]
fn callback_snapshot_reuse_dedup_and_capture_paths() {
    let src = r#"
import schema::users;

struct Inner { k: int }
struct Opts { min_id: int, inner: Inner, ptr: *int }

query reuse_snap() {
    var x = 10;
    let cb = \u -> u.id == x;
    x = 999;
    users.filter(\u -> cb(u) || cb(u)).map(\u -> { id: u.id })
}

query capture_paths(maybe_age: Maybe<int>, maybe_ids: List<Maybe<int>>, empty_ids: List<int>) {
    var v = 77;
    let opts = Opts { min_id: 5, inner: Inner { k: 12 }, ptr: &v };
    let pair = (33, "z");
    users
        .filter(\u ->
            u.id >= opts.min_id
                && u.id != opts.inner.k
                && u.id != *opts.ptr
                && u.id != pair.0
                && u.age == maybe_age
                && u.id in maybe_ids
                && !(u.id in empty_ids)
        )
        .map(\u -> { id: u.id })
}
"#;
    let out = run_query(src, "reuse_snap", vec![]);
    assert_eq!(out.params, vec![ParamValue::Scalar(MockScalar::Int(10))]);

    let out2 = run_query(
        src,
        "capture_paths",
        vec![
            Value::Unknown,
            list(vec![int(1), Value::Unknown, int(3)]),
            list(vec![]),
        ],
    );
    assert_eq!(
        out2.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(5)),
            ParamValue::Scalar(MockScalar::Int(12)),
            ParamValue::Scalar(MockScalar::Int(77)),
            ParamValue::Scalar(MockScalar::Int(33)),
            ParamValue::Unknown,
            ParamValue::List(vec![Some(MockScalar::Int(1)), None, Some(MockScalar::Int(3))]),
            ParamValue::List(vec![]),
        ]
    );
}

#[test]
fn callback_hygiene_self_join_arg_swap_factory_and_record_projection() {
    let src = r#"
import schema::users;

type UserRow = { id: int, user_id: int, name: string, active: bool, age: Maybe<int> };

fn make_eq(target: int) -> \UserRow -> bool {
    \u -> u.id == target
}

query factory_combo() {
    let f1 = make_eq(1);
    let f2 = make_eq(2);
    users.filter(\u -> f1(u) || f2(u)).map(\u -> { id: u.id })
}

query self_join_and_swap() {
    let is_active: \UserRow -> bool = \u -> u.active;
    let cmp_ids: \(UserRow, UserRow) -> bool = \(a, b) -> a.id > b.id;
    users.inner_join(
        users,
        \(a, b) -> is_active(a) && is_active(b) && cmp_ids(b, a),
        \(a, b) -> { lid: a.id, rid: b.id },
    )
}

query project_from_record_lit_and_update() {
    let bump: \UserRow -> UserRow = \u -> u { id: u.id + 1 };
    let read_id: \UserRow -> int = \r -> r.id;
    let read_swap: \{ a: int, b: int } -> int = \r -> r.a;
    let dbl: \int -> int = \x -> x * 2;
    let always: \UserRow -> bool = \_ -> true;
    users
        .filter(always)
        .map(\u -> {
            bumped: read_id(bump(u)),
            swapped: read_swap({ a: 1, b: 2 } { a => b, b => a }),
            doubled: dbl(u.id),
        })
}
"#;
    let f_out = run_query(src, "factory_combo", vec![]);
    assert_eq!(
        f_out.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(1)),
            ParamValue::Scalar(MockScalar::Int(2)),
        ]
    );
    let map_node = &f_out.graph.nodes[f_out.graph.root.0 as usize];
    let RelNodeKind::Map { input, .. } = map_node.kind else {
        panic!("expected Map root");
    };
    let RelNodeKind::Filter { row, pred, .. } = &f_out.graph.nodes[input.0 as usize].kind else {
        panic!("expected Filter");
    };
    let mut cols = Vec::new();
    collect_col_rows(pred, &mut cols);
    assert_eq!(cols, vec![(*row, "id".to_string()), (*row, "id".to_string())]);

    let sj = run_query(src, "self_join_and_swap", vec![]);
    let RelNodeKind::Join {
        left_row,
        right_row,
        pred: Some(pred),
        ..
    } = &sj.graph.nodes[sj.graph.root.0 as usize].kind
    else {
        panic!("expected Join root");
    };
    assert_ne!(left_row, right_row);
    let mut sj_cols = Vec::new();
    collect_col_rows(pred, &mut sj_cols);
    // is_active(left) && is_active(right) && (right.id > left.id)
    assert_eq!(
        sj_cols,
        vec![
            (*left_row, "active".to_string()),
            (*right_row, "active".to_string()),
            (*right_row, "id".to_string()),
            (*left_row, "id".to_string()),
        ]
    );

    let proj_out = run_query(src, "project_from_record_lit_and_update", vec![]);
    let RelNodeKind::Map { row, proj, .. } = &proj_out.graph.nodes[proj_out.graph.root.0 as usize].kind
    else {
        panic!("expected Map root");
    };
    let ScalarIrKind::RecordLit(fields) = &proj.kind else {
        panic!("expected RecordLit");
    };
    assert!(matches!(
        &fields[0].1.kind,
        ScalarIrKind::Binary { op: BinOp::Add, left, right }
            if matches!(&left.kind, ScalarIrKind::Col { row: r, field } if r == row && field == "id")
                && matches!(&right.kind, ScalarIrKind::Literal(Literal::Int(1)))
    ));
    assert!(matches!(&fields[1].1.kind, ScalarIrKind::Literal(Literal::Int(2))));
    assert!(matches!(
        &fields[2].1.kind,
        ScalarIrKind::Binary { op: BinOp::Mul, left, right }
            if matches!(&left.kind, ScalarIrKind::Col { row: r, field } if r == row && field == "id")
                && matches!(&right.kind, ScalarIrKind::Literal(Literal::Int(2)))
    ));
}

#[test]
fn join_nullability_wildcard_pred_cross_join_and_window_purity() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::tags;

query right_j() {
    users.right_join(
        orders,
        \(u, o) -> u.id == o.user_id,
        \(u, o) -> { uid: u.id, amt: o.amount },
    )
}

query outer_j() {
    users.outer_join(
        orders,
        \_ -> true,
        \(u, o) -> { uid: u.id, amt: o.amount },
    )
}

query cross_j() {
    users.map(\u -> { id: u.id }).cross_join(tags.map(\t -> { label: t.label }))
}

query merged_left() {
    users.map(\u -> { user_id: u.user_id, name: u.name }).left_join(
        orders.map(\o -> { user_id: o.user_id, amount: o.amount }),
        \(u, o) -> u.user_id == o.user_id,
    )
}

query grouped_and_window(min_amt: int) {
    orders
        .filter(\o -> o.amount >= min_amt)
        .group_by(:user_id, \o -> { user_id: o.user_id, total: sum(o.amount), n: count() })
        .window(partition(:user_id), sort(:total desc), \g -> {
            user_id: g.user_id,
            rn: row_number(),
            running: sum(g.total),
        })
}
"#;
    let rj = run_query(src, "right_j", vec![]);
    let RelNodeKind::Join {
        left_row,
        right_row,
        proj: Some(proj),
        ..
    } = &rj.graph.nodes[rj.graph.root.0 as usize].kind
    else {
        panic!("expected Join");
    };
    let ScalarIrKind::RecordLit(fs) = &proj.kind else {
        panic!("expected RecordLit");
    };
    assert!(matches!(&fs[0].1.kind, ScalarIrKind::Col { row, field } if row == left_row && field == "id"));
    assert_eq!(fs[0].1.ty, Type::maybe(Type::int()));
    assert!(matches!(&fs[1].1.kind, ScalarIrKind::Col { row, field } if row == right_row && field == "amount"));
    assert_eq!(fs[1].1.ty, Type::int());

    let oj = run_query(src, "outer_j", vec![]);
    let RelNodeKind::Join {
        proj: Some(proj), ..
    } = &oj.graph.nodes[oj.graph.root.0 as usize].kind
    else {
        panic!("expected Join");
    };
    let ScalarIrKind::RecordLit(fs) = &proj.kind else {
        panic!("expected RecordLit");
    };
    assert_eq!(fs[0].1.ty, Type::maybe(Type::int()));
    assert_eq!(fs[1].1.ty, Type::maybe(Type::int()));

    let cj = run_query(src, "cross_j", vec![]);
    assert!(matches!(
        cj.graph.nodes[cj.graph.root.0 as usize].kind,
        RelNodeKind::Join {
            kind: rpcql_core::JoinKind::Cross,
            pred: None,
            proj: None,
            ..
        }
    ));

    let ml = run_query(src, "merged_left", vec![]);
    let RelNodeKind::Join {
        merged_keys,
        proj: None,
        ..
    } = &ml.graph.nodes[ml.graph.root.0 as usize].kind
    else {
        panic!("expected Join");
    };
    assert_eq!(merged_keys, &vec![("user_id".to_string(), Type::int())]);

    let gw = run_query(src, "grouped_and_window", vec![int(50)]);
    assert_eq!(gw.params, vec![ParamValue::Scalar(MockScalar::Int(50))]);
}

// ============================================================================
// Control flow: match guards, if let, let ... else, break, continue, return
// ============================================================================

#[test]
fn control_flow_if_let_let_else_and_nested_loops() {
    let m = compile_mod(
        r#"
enum Item { Empty, Val(int), Pair { a: int, b: int } }

fn if_let_variants(opt: Maybe<int>) -> (int, int, int, ()) {
    let r1 = if let unknown = opt { 1 } else { 2 };
    let r2 = if let 5 = opt { 50 } else if let n = opt { n } else { -1 };
    let r3 = if let 1 | 2 = opt { 100 } else { 0 };
    let r4 = if let _ = opt { };
    (r1, r2, r3, r4)
}

fn let_else_loop_control(xs: List<Maybe<int>>) -> int {
    var acc = 0;
    for x in xs {
        let n = x else { continue; };
        let 1 | 2 | 3 = n else { break; };
        acc = acc + n;
    }
    acc
}

fn let_else_enum(it: Item) -> int {
    let Item::Pair { a, b } = it else {
        return -9;
    };
    a * 10 + b
}

fn nested_loops() -> (int, int) {
    var outer_hits = 0;
    var inner_sum = 0;
    var i = 0;
    while i < 3 {
        i = i + 1;
        outer_hits = outer_hits + 1;
        for j in [1, 2, 3, 4] {
            if j == 2 { continue; }
            if j == 4 { break; }
            inner_sum = inner_sum + j;
        }
    }
    for _ in ([] : List<int>) {
        outer_hits = 999;
    }
    while false {
        inner_sum = 999;
    }
    (outer_hits, inner_sum)
}

fn bare_return(flag: bool) -> int {
    var x = 1;
    let helper = fn(stop: bool, p: *int) {
        if stop {
            return;
        }
        *p = 2;
    };
    helper(flag, &x);
    x
}

import schema::users;
import schema::orders;

query early_ret_query(flag: bool) {
    if flag {
        return users.filter(\u -> u.active).map(\u -> { id: u.id });
    }
    orders.map(\o -> { id: o.order_id })
}

modify early_ret_modify(flag: bool) {
    let a = 1;
    let b = 2;
    if flag {
        return users.filter(\u -> u.id == a).delete();
    }
    users.filter(\u -> u.id == b).delete()
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    let eid = m.enums[0].id;

    assert_eq!(
        i.eval_fn("if_let_variants", Value::Unknown),
        Ok(tuple(vec![int(1), int(-1), int(0), Value::Unit]))
    );
    assert_eq!(
        i.eval_fn("if_let_variants", int(5)),
        Ok(tuple(vec![int(2), int(50), int(0), Value::Unit]))
    );
    assert_eq!(
        i.eval_fn("if_let_variants", int(2)),
        Ok(tuple(vec![int(2), int(2), int(100), Value::Unit]))
    );

    assert_eq!(
        i.eval_fn(
            "let_else_loop_control",
            list(vec![Value::Unknown, int(1), Value::Unknown, int(3), int(9), int(2)])
        ),
        Ok(int(4))
    );

    assert_eq!(
        i.eval_fn(
            "let_else_enum",
            Value::Enum {
                enum_id: eid,
                variant: "Empty".to_string(),
                payload: EnumPayload::Unit,
            }
        ),
        Ok(int(-9))
    );
    assert_eq!(
        i.eval_fn(
            "let_else_enum",
            Value::Enum {
                enum_id: eid,
                variant: "Pair".to_string(),
                payload: EnumPayload::Struct(BTreeMap::from([
                    ("a".to_string(), int(3)),
                    ("b".to_string(), int(4)),
                ])),
            }
        ),
        Ok(int(34))
    );

    assert_eq!(i.eval_fn("nested_loops", Value::Unit), Ok(tuple(vec![int(3), int(12)])));
    assert_eq!(i.eval_fn("bare_return", bool_v(true)), Ok(int(1)));
    assert_eq!(i.eval_fn("bare_return", bool_v(false)), Ok(int(2)));

    let q_t = i.eval_query("early_ret_query", vec![bool_v(true)]).unwrap();
    let q_f = i.eval_query("early_ret_query", vec![bool_v(false)]).unwrap();
    assert_eq!(root_table(&q_t.graph), "users");
    assert_eq!(root_table(&q_f.graph), "orders");

    let m_t = i.eval_modify("early_ret_modify", vec![bool_v(true)]).unwrap();
    let m_f = i.eval_modify("early_ret_modify", vec![bool_v(false)]).unwrap();
    assert_eq!(m_t.params, vec![ParamValue::Scalar(MockScalar::Int(1))]);
    assert_eq!(m_f.params, vec![ParamValue::Scalar(MockScalar::Int(2))]);
}

#[test]
fn match_guards_order_shadowing_restore_and_enum_ctors() {
    let m = compile_mod(
        r#"
enum E {
    Pair(int, string),
    Wrap((int, int)),
}

fn tick_check(c: *int, cond: bool) -> bool {
    *c = *c + 1;
    cond
}

fn guard_order_and_shadow(v: int) -> (int, int, int) {
    var checks = 0;
    let x = 777;
    let res = match v {
        x if tick_check(&checks, x > 100) => x + 1,
        x if tick_check(&checks, x > 10) => x + 2,
        1 | 2 if tick_check(&checks, v == 2) => 20,
        x => x,
    };
    (res, checks, x)
}

fn guard_break_restores_outer(xs: List<int>) -> (int, int) {
    let x = 50;
    var out = 0;
    for item in xs {
        let delta = match item {
            x if { if x < 0 { break; } x > 10 } => x,
            _ => 1,
        };
        out = out + delta;
    }
    (out, x)
}

fn guard_return(v: int) -> int {
    match v {
        x if { if x == 9 { return 99; } false } => 1,
        _ => 2,
    }
}

fn test_ctors() -> (E, E) {
    let cp = E::Pair;
    let cw = E::Wrap;
    (cp(1, "ok"), cw((3, 4)))
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    assert_eq!(i.eval_fn("guard_order_and_shadow", int(200)), Ok(tuple(vec![int(201), int(1), int(777)])));
    assert_eq!(i.eval_fn("guard_order_and_shadow", int(20)), Ok(tuple(vec![int(22), int(2), int(777)])));
    assert_eq!(i.eval_fn("guard_order_and_shadow", int(2)), Ok(tuple(vec![int(20), int(3), int(777)])));
    assert_eq!(i.eval_fn("guard_order_and_shadow", int(1)), Ok(tuple(vec![int(1), int(3), int(777)])));
    assert_eq!(i.eval_fn("guard_order_and_shadow", int(5)), Ok(tuple(vec![int(5), int(2), int(777)])));

    assert_eq!(
        i.eval_fn("guard_break_restores_outer", list(vec![int(1), int(15), int(-1), int(20)])),
        Ok(tuple(vec![int(16), int(50)]))
    );
    assert_eq!(i.eval_fn("guard_return", int(9)), Ok(int(99)));
    assert_eq!(i.eval_fn("guard_return", int(0)), Ok(int(2)));

    let eid = m.enums[0].id;
    assert_eq!(
        i.eval_fn("test_ctors", Value::Unit),
        Ok(tuple(vec![
            Value::Enum {
                enum_id: eid,
                variant: "Pair".to_string(),
                payload: EnumPayload::Tuple(vec![int(1), str_v("ok")]),
            },
            Value::Enum {
                enum_id: eid,
                variant: "Wrap".to_string(),
                payload: EnumPayload::Tuple(vec![tuple(vec![int(3), int(4)])]),
            },
        ]))
    );
}

// ============================================================================
// EvalValueOutput / ResultTemplate ordering & max_queries
// ============================================================================

#[test]
fn eval_query_value_enum_tuple_list_maybe_reuse_and_budget() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::tags;

enum Choice {
    None,
    Two(rel { id: int }, First<{ order_id: int }>),
    Named {
        first_slot: rel { tag_id: int },
        second_slot: One<{ id: int }>,
    },
}

struct Bundle {
    head: Maybe<rel { id: int }>,
    choice: Choice,
    items: List<rel { order_id: int }>,
    dup: (rel { tag_id: int }, rel { tag_id: int }),
}

query pure_scalar() -> int { 42 }
query pure_unit() -> () { }

query bundle(include_head: bool, kind: int) -> Bundle {
    let u = users.map(\u -> { id: u.id });
    let o = orders.map(\o -> { order_id: o.order_id });
    let t = tags.map(\t -> { tag_id: t.tag_id });
    let head = if include_head { u } else { (unknown : Maybe<rel { id: int }>) };
    let choice = if kind == 0 {
        Choice::None
    } else if kind == 1 {
        Choice::Two(u, o.first())
    } else {
        // Initialized in reverse declaration order; slots must still follow declaration order.
        Choice::Named { second_slot: u.one(), first_slot: t }
    };
    Bundle {
        dup: (t, t),
        items: [o],
        choice: choice,
        head: head,
    }
}
"#;
    let m = compile_mod(src);
    let zero_q = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_queries: 0,
        ..Budgets::default()
    });
    let sc = zero_q.eval_query_value("pure_scalar", vec![]).unwrap();
    assert!(sc.queries.is_empty());
    assert_eq!(sc.template, ResultTemplate::Scalar(MockScalar::Int(42)));
    let un = zero_q.eval_query_value("pure_unit", vec![]).unwrap();
    assert!(un.queries.is_empty());
    assert_eq!(un.template, ResultTemplate::Unit);

    let interp = Interpreter::new(&m, &MockRuntime);

    // kind == 2, include_head == false: head=unknown (0 slots), Named{first_slot=tags(0), second_slot=users.one()(1)}, items=[orders(2)], dup=(tags(3), tags(4))
    let out = interp
        .eval_query_value("bundle", vec![bool_v(false), int(2)])
        .unwrap();
    assert_eq!(out.queries.len(), 5);
    assert_eq!(root_table(&out.queries[0].graph), "tags");
    assert_eq!(out.queries[0].cardinality, RowCardinality::Many);
    assert_eq!(root_table(&out.queries[1].graph), "users");
    assert_eq!(out.queries[1].cardinality, RowCardinality::One);
    assert!(matches!(
        out.queries[1].graph.nodes[out.queries[1].graph.root.0 as usize].kind,
        RelNodeKind::Limit { count: 2, .. }
    ));
    assert_eq!(root_table(&out.queries[2].graph), "orders");
    assert_eq!(root_table(&out.queries[3].graph), "tags");
    assert_eq!(root_table(&out.queries[4].graph), "tags");
    assert_eq!(out.queries[3].graph.root, out.queries[4].graph.root);

    let ResultTemplate::Struct { fields, .. } = &out.template else {
        panic!("expected Struct template");
    };
    assert_eq!(fields[0], ("head".to_string(), ResultTemplate::Unknown));
    match &fields[1].1 {
        ResultTemplate::Enum {
            variant,
            payload: EnumTemplatePayload::Struct(vfs),
            ..
        } => {
            assert_eq!(variant, "Named");
            assert_eq!(vfs[0], ("first_slot".to_string(), ResultTemplate::Query(0)));
            assert_eq!(vfs[1], ("second_slot".to_string(), ResultTemplate::Query(1)));
        }
        other => panic!("unexpected choice template: {other:?}"),
    }
    assert_eq!(
        fields[2],
        ("items".to_string(), ResultTemplate::List(vec![ResultTemplate::Query(2)]))
    );
    assert_eq!(
        fields[3],
        (
            "dup".to_string(),
            ResultTemplate::Tuple(vec![ResultTemplate::Query(3), ResultTemplate::Query(4)])
        )
    );

    // Exact boundary: 5 succeeds, 4 fails.
    let exact5 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_queries: 5,
        ..Budgets::default()
    });
    assert!(exact5.eval_query_value("bundle", vec![bool_v(false), int(2)]).is_ok());
    assert_eq!(
        exact5.eval_query_value("bundle", vec![bool_v(true), int(2)]),
        Err(RuntimeError::QueryBudgetExceeded(5))
    );

    // kind == 1, include_head == true: head=users(0), Two(users(1), orders.first()(2)), items=[orders(3)], dup=(tags(4), tags(5))
    let out1 = interp
        .eval_query_value("bundle", vec![bool_v(true), int(1)])
        .unwrap();
    assert_eq!(out1.queries.len(), 6);
    assert_eq!(out1.queries[2].cardinality, RowCardinality::Optional);
    assert!(matches!(
        out1.queries[2].graph.nodes[out1.queries[2].graph.root.0 as usize].kind,
        RelNodeKind::Limit { count: 1, .. }
    ));

    // kind == 0, include_head == false: 3 slots (items + dup).
    let out0 = interp
        .eval_query_value("bundle", vec![bool_v(false), int(0)])
        .unwrap();
    assert_eq!(out0.queries.len(), 3);
}

#[test]
#[ignore = "BUG: eval_query ignores Budgets::max_queries == 0 and returns Ok instead of Err(QueryBudgetExceeded(0)), unlike eval_query_value (rpcql-interp/src/eval.rs:167)"]
fn eval_query_enforces_max_queries_zero() {
    let m = compile_mod(
        r#"
import schema::users;
query q() { users.map(\u -> { id: u.id }) }
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_queries: 0,
        ..Budgets::default()
    });
    assert_eq!(
        interp.eval_query_value("q", vec![]),
        Err(RuntimeError::QueryBudgetExceeded(0))
    );
    assert_eq!(
        interp.eval_query("q", vec![]),
        Err(RuntimeError::QueryBudgetExceeded(0))
    );
}

// ============================================================================
// Value::Locked & RelGraph.row_lock & entry-point error paths
// ============================================================================

#[test]
fn row_locks_all_modes_waits_cardinalities_and_entrypoint_errors() {
    let src = r#"
import schema::users;

query unlocked() { users.map(\u -> { id: u.id }) }
query upd() { users.map(\u -> { id: u.id }).lock_for_update() }
query upd_nw() { users.map(\u -> { id: u.id }).lock_for_update(nowait) }
query upd_sl() { users.map(\u -> { id: u.id }).lock_for_update(skip_locked) }
query shr() { users.map(\u -> { id: u.id }).lock_for_share() }
query shr_nw() { users.map(\u -> { id: u.id }).lock_for_share(nowait) }
query shr_sl() { users.map(\u -> { id: u.id }).lock_for_share(skip_locked) }
query one_locked() { users.map(\u -> { id: u.id }).one().lock_for_update() }
query with_arg(x: int) { users.filter(\u -> u.id == x).map(\u -> { id: u.id }) }

query mixed_locks() {
    let r = users.map(\u -> { id: u.id });
    (
        r,
        r.lock_for_update(skip_locked),
        r.first().lock_for_share(nowait),
        r.one().lock_for_update(),
    )
}
"#;
    let m = compile_mod(src);
    let interp = Interpreter::new(&m, &MockRuntime);

    assert_eq!(interp.eval_query("unlocked", vec![]).unwrap().graph.row_lock, None);
    let cases = [
        ("upd", RowLockMode::Update, RowLockWait::Wait),
        ("upd_nw", RowLockMode::Update, RowLockWait::NoWait),
        ("upd_sl", RowLockMode::Update, RowLockWait::SkipLocked),
        ("shr", RowLockMode::Share, RowLockWait::Wait),
        ("shr_nw", RowLockMode::Share, RowLockWait::NoWait),
        ("shr_sl", RowLockMode::Share, RowLockWait::SkipLocked),
    ];
    for (name, mode, wait) in cases {
        assert_eq!(
            interp.eval_query(name, vec![]).unwrap().graph.row_lock,
            Some(RowLock { mode, wait }),
            "query {name}"
        );
    }

    assert!(matches!(
        interp.eval_query("one_locked", vec![]),
        Err(RuntimeError::InternalTypeError(_))
    ));

    let mixed = interp.eval_query_value("mixed_locks", vec![]).unwrap();
    assert_eq!(mixed.queries.len(), 4);
    assert_eq!(mixed.queries[0].cardinality, RowCardinality::Many);
    assert_eq!(mixed.queries[0].graph.row_lock, None);
    assert_eq!(mixed.queries[1].cardinality, RowCardinality::Many);
    assert_eq!(
        mixed.queries[1].graph.row_lock,
        Some(RowLock {
            mode: RowLockMode::Update,
            wait: RowLockWait::SkipLocked,
        })
    );
    assert_eq!(mixed.queries[2].cardinality, RowCardinality::Optional);
    assert_eq!(
        mixed.queries[2].graph.row_lock,
        Some(RowLock {
            mode: RowLockMode::Share,
            wait: RowLockWait::NoWait,
        })
    );
    assert_eq!(mixed.queries[3].cardinality, RowCardinality::One);
    assert_eq!(
        mixed.queries[3].graph.row_lock,
        Some(RowLock {
            mode: RowLockMode::Update,
            wait: RowLockWait::Wait,
        })
    );

    assert_eq!(
        interp.eval_query("missing", vec![]),
        Err(RuntimeError::UnknownQuery("missing".to_string()))
    );
    assert_eq!(
        interp.eval_query_value("missing", vec![]),
        Err(RuntimeError::UnknownQuery("missing".to_string()))
    );
    assert_eq!(
        interp.eval_modify("missing", vec![]),
        Err(RuntimeError::UnknownQuery("missing".to_string()))
    );
    assert_eq!(
        interp.eval_fn("missing", Value::Unit),
        Err(RuntimeError::UnknownQuery("missing".to_string()))
    );
    assert_eq!(
        interp.eval_query("with_arg", vec![]),
        Err(RuntimeError::WrongArgumentCount { expected: 1, found: 0 })
    );
    assert_eq!(
        interp.eval_query_value("with_arg", vec![int(1), int(2)]),
        Err(RuntimeError::WrongArgumentCount { expected: 1, found: 2 })
    );
}

// ============================================================================
// ModPlan extraction & dynamic empty updaters
// ============================================================================

#[test]
fn mod_plan_insert_values_default_rel_and_bulk_list() {
    let src = r#"
import schema::notes;
import schema::tags;

struct NewTag { tag_id: int, label: string }
type UserRow = { id: int, user_id: int, name: string, active: bool, age: Maybe<int> };
type OrderRow = { order_id: int, user_id: int, amount: int };
type TagRow = { tag_id: int, label: string };
struct NewNote { body: Maybe<string> }

modify ins_default() { notes.insert({}) }
modify ins_val(b: Maybe<string>) { notes.insert({ body: b }) }
modify ins_rel() { tags.insert(tags.map(\t -> { tag_id: t.tag_id + 1, label: t.label })) }
modify ins_list(rows: List<NewTag>) { tags.insert(rows) }
modify ins_notes(rows: List<NewNote>) { notes.insert(rows) }
"#;
    let m = compile_mod(src);
    let i = Interpreter::new(&m, &MockRuntime);

    let def = run_modify(src, "ins_default", vec![]);
    assert_eq!(def.plan.table, "notes");
    assert!(matches!(
        def.plan.kind,
        ModPlanKind::InsertValues {
            ref columns,
            ref values,
            on_conflict: None,
        } if columns.is_empty() && values.is_empty()
    ));

    let val = run_modify(src, "ins_val", vec![Value::Unknown]);
    assert_eq!(val.params, vec![ParamValue::Unknown]);
    assert!(matches!(
        val.plan.kind,
        ModPlanKind::InsertValues { ref columns, ref values, .. }
            if columns == &vec!["body".to_string()] && values.len() == 1
    ));

    let rel = run_modify(src, "ins_rel", vec![]);
    assert!(matches!(
        rel.plan.kind,
        ModPlanKind::InsertRel { ref columns, on_conflict: None, .. }
            if columns == &vec!["label".to_string(), "tag_id".to_string()]
    ));

    let empty = run_modify(src, "ins_list", vec![list(vec![])]);
    assert!(empty.params.is_empty());
    assert!(matches!(
        empty.plan.kind,
        ModPlanKind::InsertMany { ref rows, .. } if rows.is_empty()
    ));

    let note_sid = m.structs.iter().find(|s| s.name == "NewNote").unwrap().id;
    let note_rows = list(vec![
        Value::Struct {
            struct_id: note_sid,
            fields: BTreeMap::from([("body".to_string(), str_v("hello"))]),
        },
        Value::Struct {
            struct_id: note_sid,
            fields: BTreeMap::from([("body".to_string(), Value::Unknown)]),
        },
    ]);
    let bulk = i.eval_modify("ins_notes", vec![note_rows]).unwrap();
    assert_eq!(
        bulk.params,
        vec![
            ParamValue::Scalar(MockScalar::Str("hello".to_string())),
            ParamValue::Unknown,
        ]
    );
    let ModPlanKind::InsertMany { columns, rows, .. } = bulk.plan.kind else {
        panic!("expected InsertMany");
    };
    assert_eq!(columns, vec!["body".to_string()]);
    assert_eq!(rows.len(), 2);
}

#[test]
fn mod_plan_chained_filters_exists_update_from_join_and_delete() {
    let src = r#"
import schema::users;
import schema::orders;

modify chained_update() {
    users
        .filter(\u -> u.id > 1)
        .filter_join(orders, \(u, o) -> u.id == o.user_id && o.amount > 10)
        .filter(\u -> u.active)
        .exclude_join(orders, \(u, o) -> u.id == o.user_id && o.amount > 100)
        .filter(\u -> u.id < 50)
        .update(\u -> u { id: u.user_id, user_id: u.id })
        .returning(\u -> { id: u.id })
}

modify chained_delete() {
    users
        .exclude_join(orders, \(u, o) -> u.id == o.user_id)
        .filter(\u -> !u.active)
        .delete()
}

modify ufj_unfiltered() {
    users.update_from_join(
        orders,
        \(u, o) -> u.id == o.user_id,
        \(t, s) -> t { age: s.amount },
    )
}

modify ufj_filtered_returning() {
    users
        .filter(\u -> u.active)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .update_from_join(
            orders.filter(\o -> o.amount > 0),
            \(u, o) -> u.id == o.user_id,
            \(t, s) -> t { age: s.amount, name: t.name },
        )
        .returning(\u -> { id: u.id, age: u.age })
}
"#;
    let upd = run_modify(src, "chained_update", vec![]);
    assert_eq!(upd.plan.table, "users");
    assert!(upd.plan.returning.is_some());
    let ModPlanKind::Update {
        predicates,
        exists_filters,
        from,
        assignments,
        row,
    } = upd.plan.kind
    else {
        panic!("expected Update");
    };
    assert!(from.is_none());
    assert_eq!(predicates.len(), 3);
    assert!(matches!(
        &predicates[0].1.kind,
        ScalarIrKind::Binary { right, .. } if matches!(&right.kind, ScalarIrKind::Literal(Literal::Int(1)))
    ));
    assert!(matches!(
        &predicates[1].1.kind,
        ScalarIrKind::Col { field, .. } if field == "active"
    ));
    assert!(matches!(
        &predicates[2].1.kind,
        ScalarIrKind::Binary { right, .. } if matches!(&right.kind, ScalarIrKind::Literal(Literal::Int(50)))
    ));
    assert_eq!(exists_filters.len(), 2);
    assert!(exists_filters[0].positive);
    assert!(!exists_filters[1].positive);
    // Simultaneous swap reads both columns from `row`.
    assert_eq!(assignments.len(), 2);
    assert_eq!(assignments[0].0, "id");
    assert!(matches!(&assignments[0].1.kind, ScalarIrKind::Col { row: r, field } if *r == row && field == "user_id"));
    assert_eq!(assignments[1].0, "user_id");
    assert!(matches!(&assignments[1].1.kind, ScalarIrKind::Col { row: r, field } if *r == row && field == "id"));

    let del = run_modify(src, "chained_delete", vec![]);
    let ModPlanKind::Delete {
        predicates,
        exists_filters,
    } = del.plan.kind
    else {
        panic!("expected Delete");
    };
    assert_eq!(predicates.len(), 1);
    assert_eq!(exists_filters.len(), 1);
    assert!(!exists_filters[0].positive);

    let ufj = run_modify(src, "ufj_unfiltered", vec![]);
    let ModPlanKind::Update {
        predicates,
        exists_filters,
        from: Some(from),
        assignments,
        row,
    } = ufj.plan.kind
    else {
        panic!("expected Update with from");
    };
    assert!(predicates.is_empty());
    assert!(exists_filters.is_empty());
    assert_ne!(row, from.source_row);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].0, "age");
    assert!(matches!(
        &assignments[0].1.kind,
        ScalarIrKind::Col { row: r, field } if *r == from.source_row && field == "amount"
    ));

    let ufj_f = run_modify(src, "ufj_filtered_returning", vec![]);
    assert!(ufj_f.plan.returning.is_some());
    let ModPlanKind::Update {
        predicates,
        exists_filters,
        from: Some(_),
        assignments,
        ..
    } = ufj_f.plan.kind
    else {
        panic!("expected Update with from");
    };
    assert_eq!(predicates.len(), 1);
    assert_eq!(exists_filters.len(), 1);
    assert_eq!(assignments.len(), 2);
}

#[test]
fn mod_plan_on_conflict_returning_and_dynamic_empty_updaters() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::tags;

struct NewTag { tag_id: int, label: string }
type UserRow = { id: int, user_id: int, name: string, active: bool, age: Maybe<int> };
type OrderRow = { order_id: int, user_id: int, amount: int };
type TagRow = { tag_id: int, label: string };

modify oc_bare() {
    tags.insert({ tag_id: 1, label: "a" }).on_conflict()
}

modify oc_targeted_nothing() {
    tags.insert({ tag_id: 1, label: "a" }).on_conflict(:tag_id)
}

modify oc_update_returning() {
    users
        .insert({ id: 1, user_id: 2, name: "a", active: true })
        .on_conflict(:id, :user_id, \(e, x) -> e { name: x.name, age: e.age ?? x.age })
        .returning(\r -> { id: r.id, name: r.name })
}

modify oc_rel_and_list(rows: List<NewTag>) {
    tags.insert(rows).on_conflict(:tag_id, \(e, x) -> e { label: x.label })
}

modify dyn_update(set_a: bool, set_b: bool) {
    var upd: \UserRow -> UserRow = \u -> u;
    if set_a {
        let prev = upd;
        upd = \u -> prev(u) { name: "first" };
    }
    if set_b {
        let prev = upd;
        upd = \u -> prev(u) { name: "second", active: false };
    }
    users.filter(\u -> u.id == 1).update(upd).returning(\u -> { id: u.id })
}

modify dyn_on_conflict(apply: bool) {
    var upd: \(TagRow, TagRow) -> TagRow = \(e, x) -> e;
    if apply {
        let prev = upd;
        upd = \(e, x) -> prev(e, x) { label: x.label };
    }
    tags.insert({ tag_id: 1, label: "a" }).on_conflict(:tag_id, upd)
}

modify dyn_ufj(apply: bool) {
    var upd: \(UserRow, OrderRow) -> UserRow = \(u, o) -> u;
    if apply {
        let prev = upd;
        upd = \(u, o) -> prev(u, o) { user_id: o.amount };
    }
    users.update_from_join(orders, \(u, o) -> u.id == o.user_id, upd)
}
"#;
    let bare = run_modify(src, "oc_bare", vec![]);
    assert!(matches!(
        bare.plan.kind,
        ModPlanKind::InsertValues {
            on_conflict: Some(ref oc),
            ..
        } if oc.target.is_empty() && oc.action == OnConflictAction::DoNothing
    ));

    let targeted = run_modify(src, "oc_targeted_nothing", vec![]);
    assert!(matches!(
        targeted.plan.kind,
        ModPlanKind::InsertValues {
            on_conflict: Some(ref oc),
            ..
        } if oc.target == vec!["tag_id".to_string()] && oc.action == OnConflictAction::DoNothing
    ));

    let oc_upd = run_modify(src, "oc_update_returning", vec![]);
    let Some(ret) = &oc_upd.plan.returning else {
        panic!("expected returning clause");
    };
    let mut ret_cols = Vec::new();
    collect_col_rows(&ret.proj, &mut ret_cols);
    assert_eq!(
        ret_cols,
        vec![(ret.row, "id".to_string()), (ret.row, "name".to_string())]
    );
    let ModPlanKind::InsertValues {
        on_conflict: Some(oc),
        ..
    } = oc_upd.plan.kind
    else {
        panic!("expected InsertValues with on_conflict");
    };
    assert_eq!(oc.target, vec!["id".to_string(), "user_id".to_string()]);
    let OnConflictAction::DoUpdate {
        existing_row,
        excluded_row,
        assignments,
    } = oc.action
    else {
        panic!("expected DoUpdate");
    };
    assert_ne!(existing_row, excluded_row);
    assert_eq!(assignments[0].0, "age");
    let mut age_cols = Vec::new();
    collect_col_rows(&assignments[0].1, &mut age_cols);
    assert_eq!(
        age_cols,
        vec![
            (existing_row, "age".to_string()),
            (excluded_row, "age".to_string()),
        ]
    );
    assert_eq!(assignments[1].0, "name");
    assert!(matches!(
        &assignments[1].1.kind,
        ScalarIrKind::Col { row, field } if *row == excluded_row && field == "name"
    ));

    let oc_list = run_modify(src, "oc_rel_and_list", vec![list(vec![])]);
    assert!(matches!(
        oc_list.plan.kind,
        ModPlanKind::InsertMany {
            on_conflict: Some(_),
            ..
        }
    ));

    // Dynamic empty updaters
    let du_empty = run_modify(src, "dyn_update", vec![bool_v(false), bool_v(false)]);
    assert!(du_empty.plan.returning.is_some());
    assert!(matches!(
        du_empty.plan.kind,
        ModPlanKind::Update { ref assignments, .. } if assignments.is_empty()
    ));
    // Overwriting same column: last write wins ("second").
    let du_both = run_modify(src, "dyn_update", vec![bool_v(true), bool_v(true)]);
    let ModPlanKind::Update { assignments, .. } = du_both.plan.kind else {
        panic!("expected Update");
    };
    assert_eq!(assignments.len(), 2);
    assert_eq!(assignments[0].0, "active");
    assert_eq!(assignments[1].0, "name");
    assert!(matches!(
        &assignments[1].1.kind,
        ScalarIrKind::Literal(Literal::String(s)) if s == "second"
    ));

    let doc_empty = run_modify(src, "dyn_on_conflict", vec![bool_v(false)]);
    assert!(matches!(
        doc_empty.plan.kind,
        ModPlanKind::InsertValues {
            on_conflict: Some(ref oc),
            ..
        } if matches!(&oc.action, OnConflictAction::DoUpdate { assignments, .. } if assignments.is_empty())
    ));
    let doc_set = run_modify(src, "dyn_on_conflict", vec![bool_v(true)]);
    assert!(matches!(
        doc_set.plan.kind,
        ModPlanKind::InsertValues {
            on_conflict: Some(ref oc),
            ..
        } if matches!(&oc.action, OnConflictAction::DoUpdate { assignments, .. } if assignments.len() == 1)
    ));

    let dufj_empty = run_modify(src, "dyn_ufj", vec![bool_v(false)]);
    assert!(matches!(
        dufj_empty.plan.kind,
        ModPlanKind::Update { ref assignments, from: Some(_), .. } if assignments.is_empty()
    ));
    let dufj_set = run_modify(src, "dyn_ufj", vec![bool_v(true)]);
    assert!(matches!(
        dufj_set.plan.kind,
        ModPlanKind::Update { ref assignments, from: Some(_), .. } if assignments.len() == 1
    ));
}

// ============================================================================
// eval_cast
// ============================================================================

#[test]
fn eval_cast_conversions_errors_maybe_and_query_phase() {
    let m = compile_mod(
        r#"
fn i_to_f(x: int) -> float64 { cast(x, float64) }
fn f_to_i(x: float64) -> int { cast(x, int) }
fn f_to_i64(x: float64) -> int64 { cast(x, int64) }
fn i_to_i64(x: int) -> int64 { cast(x, int64) }
fn b_to_s(x: bool) -> string { cast(x, string) }
fn i_to_s(x: int) -> string { cast(x, string) }
fn f_to_s(x: float64) -> string { cast(x, string) }
fn s_to_i(x: string) -> int { cast(x, int) }
fn s_to_f(x: string) -> float64 { cast(x, float64) }
fn s_to_b(x: string) -> bool { cast(x, bool) }
fn s_to_uuid(x: string) -> uuid { cast(x, uuid) }
fn uuid_roundtrip(x: string) -> (uuid, string) {
    let u = cast(x, uuid);
    (cast(u, uuid), cast(u, string))
}
fn uuid_to_ts(x: string) -> timestamp {
    let u = cast(x, uuid);
    cast(u, timestamp)
}
fn i_to_b(x: int) -> bool { cast(x, bool) }
fn maybe_s_to_i(x: Maybe<string>) -> Maybe<int> { cast(x, int) }

import schema::users;
query q_cast() { users.map(\u -> { s: cast(u.id, string) }) }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    assert_eq!(i.eval_fn("i_to_f", int(42)), Ok(float_v(42.0)));
    assert_eq!(i.eval_fn("f_to_i", float_v(3.9)), Ok(int(3)));
    assert_eq!(i.eval_fn("f_to_i", float_v(-3.9)), Ok(int(-3)));
    assert_eq!(i.eval_fn("f_to_i64", float_v(2.5)), Ok(int(2)));
    assert_eq!(i.eval_fn("i_to_i64", int(7)), Ok(int(7)));
    assert_eq!(i.eval_fn("b_to_s", bool_v(true)), Ok(str_v("true")));
    assert_eq!(i.eval_fn("b_to_s", bool_v(false)), Ok(str_v("false")));
    assert_eq!(i.eval_fn("i_to_s", int(-12)), Ok(str_v("-12")));
    assert_eq!(i.eval_fn("f_to_s", float_v(1.5)), Ok(str_v("1.5")));
    assert_eq!(i.eval_fn("s_to_i", str_v(" -42 ")), Ok(int(-42)));
    assert_eq!(i.eval_fn("s_to_f", str_v(" 3.25 ")), Ok(float_v(3.25)));
    assert_eq!(i.eval_fn("s_to_b", str_v("true")), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("s_to_b", str_v(" 1 ")), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("s_to_b", str_v("false")), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("s_to_b", str_v("0")), Ok(bool_v(false)));

    assert_eq!(i.eval_fn("s_to_uuid", str_v("abc")), Ok(opaque_v("uuid", "abc")));
    assert_eq!(
        i.eval_fn("uuid_roundtrip", str_v("abc")),
        Ok(tuple(vec![opaque_v("uuid", "abc"), str_v("abc")]))
    );

    assert!(matches!(i.eval_fn("s_to_i", str_v("nope")), Err(RuntimeError::HostError(_))));
    assert!(matches!(i.eval_fn("s_to_f", str_v("nope")), Err(RuntimeError::HostError(_))));
    assert!(matches!(i.eval_fn("s_to_b", str_v("yes")), Err(RuntimeError::HostError(_))));
    assert!(matches!(i.eval_fn("uuid_to_ts", str_v("abc")), Err(RuntimeError::HostError(_))));
    assert!(matches!(i.eval_fn("i_to_b", int(1)), Err(RuntimeError::HostError(_))));

    assert_eq!(i.eval_fn("maybe_s_to_i", Value::Unknown), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("maybe_s_to_i", str_v("9")), Ok(int(9)));

    let q = i.eval_query("q_cast", vec![]).unwrap();
    let RelNodeKind::Map { proj, .. } = &q.graph.nodes[q.graph.root.0 as usize].kind else {
        panic!("expected Map");
    };
    let ScalarIrKind::RecordLit(fs) = &proj.kind else {
        panic!("expected RecordLit");
    };
    assert!(matches!(&fs[0].1.kind, ScalarIrKind::Cast { target, .. } if target.as_str() == "string"));
}

// ============================================================================
// Budgets: step, call depth, AST nodes, arena cells
// ============================================================================

#[test]
fn budgets_exact_boundaries_for_steps_depth_ast_and_arena() {
    let m = compile_mod(
        r#"
struct Pair { a: int, b: int }

fn leaf(x: int) -> int { x + 1 }
fn one_call(x: int) -> int { leaf(x) }
fn closure_call(x: int) -> int {
    let f = fn(y: int) -> y + 1;
    f(x)
}
fn seq_calls() -> int {
    var i = 0;
    var acc = 0;
    while i < 10 {
        acc = acc + leaf(i);
        i = i + 1;
    }
    acc
}
fn rec(n: int) -> int {
    if n <= 0 { 0 } else { 1 + rec(n - 1) }
}

fn no_escape() -> int {
    var x = 1;
    x = 2;
    x
}
fn one_escaped_struct() -> int {
    var s = Pair { a: 1, b: 2 };
    let pa = &s.a;
    let pb = &s.b;
    let pa2 = &*pa;
    *pa2 + *pb
}
fn make_cell(x: int) -> *int {
    var y = x;
    &y
}
fn three_seq_cells() -> int {
    let a = make_cell(1);
    let b = make_cell(2);
    let c = make_cell(3);
    *a + *b + *c
}
fn two_anon() -> int {
    let a = &1;
    let b = &2;
    *a + *b
}

import schema::users;
query scan_map() { users.filter(\u -> u.active).map(\u -> { id: u.id }) }
"#,
    );

    // Step budget: find minimal exact budget.
    let zero_steps = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_steps: 0,
        ..Budgets::default()
    });
    assert_eq!(zero_steps.eval_fn("leaf", int(1)), Err(RuntimeError::StepBudgetExceeded(0)));
    let min_steps = (1..=50)
        .find(|&s| {
            Interpreter::new(&m, &MockRuntime)
                .with_budgets(Budgets {
                    max_steps: s,
                    ..Budgets::default()
                })
                .eval_fn("leaf", int(1))
                .is_ok()
        })
        .expect("leaf should fit within 50 steps");
    assert_eq!(
        Interpreter::new(&m, &MockRuntime)
            .with_budgets(Budgets {
                max_steps: min_steps - 1,
                ..Budgets::default()
            })
            .eval_fn("leaf", int(1)),
        Err(RuntimeError::StepBudgetExceeded(min_steps - 1))
    );

    // Call depth budget.
    let d0 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_call_depth: 0,
        ..Budgets::default()
    });
    assert_eq!(d0.eval_fn("leaf", int(1)), Err(RuntimeError::CallDepthExceeded(0)));

    let d1 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_call_depth: 1,
        ..Budgets::default()
    });
    assert_eq!(d1.eval_fn("leaf", int(1)), Ok(int(2)));
    assert_eq!(d1.eval_fn("one_call", int(1)), Err(RuntimeError::CallDepthExceeded(1)));
    assert_eq!(d1.eval_fn("closure_call", int(1)), Err(RuntimeError::CallDepthExceeded(1)));

    let d2 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_call_depth: 2,
        ..Budgets::default()
    });
    assert_eq!(d2.eval_fn("seq_calls", Value::Unit), Ok(int(55)));
    assert_eq!(d2.eval_fn("rec", int(1)), Ok(int(1)));
    assert_eq!(d2.eval_fn("rec", int(2)), Err(RuntimeError::CallDepthExceeded(2)));

    // AST node budget: exact boundary.
    let a0 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_ast_nodes: 0,
        ..Budgets::default()
    });
    assert_eq!(a0.eval_query("scan_map", vec![]), Err(RuntimeError::AstNodeBudgetExceeded(0)));
    let min_ast = (1..=50)
        .find(|&n| {
            Interpreter::new(&m, &MockRuntime)
                .with_budgets(Budgets {
                    max_ast_nodes: n,
                    ..Budgets::default()
                })
                .eval_query("scan_map", vec![])
                .is_ok()
        })
        .expect("scan_map should fit within 50 AST nodes");
    assert_eq!(
        Interpreter::new(&m, &MockRuntime)
            .with_budgets(Budgets {
                max_ast_nodes: min_ast - 1,
                ..Budgets::default()
            })
            .eval_query("scan_map", vec![]),
        Err(RuntimeError::AstNodeBudgetExceeded(min_ast - 1))
    );

    // Arena cell budget.
    let c0 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_arena_cells: 0,
        ..Budgets::default()
    });
    assert_eq!(c0.eval_fn("no_escape", Value::Unit), Ok(int(2)));
    assert_eq!(c0.eval_fn("one_escaped_struct", Value::Unit), Err(RuntimeError::ArenaBudgetExceeded(0)));
    assert_eq!(c0.eval_fn("two_anon", Value::Unit), Err(RuntimeError::ArenaBudgetExceeded(0)));

    let c1 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_arena_cells: 1,
        ..Budgets::default()
    });
    assert_eq!(c1.eval_fn("one_escaped_struct", Value::Unit), Ok(int(3)));
    assert_eq!(c1.eval_fn("two_anon", Value::Unit), Err(RuntimeError::ArenaBudgetExceeded(1)));

    // Arena cells are per-invocation (not freed on fn return).
    let c2 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_arena_cells: 2,
        ..Budgets::default()
    });
    assert_eq!(c2.eval_fn("three_seq_cells", Value::Unit), Err(RuntimeError::ArenaBudgetExceeded(2)));
    let c3 = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_arena_cells: 3,
        ..Budgets::default()
    });
    assert_eq!(c3.eval_fn("three_seq_cells", Value::Unit), Ok(int(6)));
}

#[test]
#[ignore = "BUG: eval_insert(InsertSourceIr::List) never charges ast_budget, returning Ok for 10x2 Param nodes under max_ast_nodes=5 (rpcql-interp/src/eval.rs:1707)"]
fn budgets_bulk_insert_charges_ast_node_budget() {
    let m = compile_mod(
        r#"
import schema::tags;
struct NewTag { tag_id: int, label: string }
type UserRow = { id: int, user_id: int, name: string, active: bool, age: Maybe<int> };
type OrderRow = { order_id: int, user_id: int, amount: int };
type TagRow = { tag_id: int, label: string };
modify bulk(rows: List<NewTag>) { tags.insert(rows) }
"#,
    );
    let sid = m.structs.iter().find(|s| s.name == "NewTag").unwrap().id;
    let rows: Vec<Value<MockScalar>> = (0..10)
        .map(|k| Value::Struct {
            struct_id: sid,
            fields: BTreeMap::from([
                ("tag_id".to_string(), int(k)),
                ("label".to_string(), str_v("x")),
            ]),
        })
        .collect();
    let interp = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_ast_nodes: 5,
        ..Budgets::default()
    });
    assert_eq!(
        interp.eval_modify("bulk", vec![list(rows)]),
        Err(RuntimeError::AstNodeBudgetExceeded(5))
    );
}

#[test]
#[ignore = "BUG: Budgets::default().max_call_depth (128) overflows default 2MB thread stack in debug mode instead of returning CallDepthExceeded(128)"]
fn default_call_depth_budget_hits_error_before_stack_overflow() {
    if std::env::var_os("RPCQL_INTERP_STACK_PROBE").is_some() {
        let m = compile_mod("fn inf(n: int) -> int { inf(n + 1) }");
        let interp = Interpreter::new(&m, &MockRuntime);
        let res = interp.eval_fn("inf", int(0));
        assert_eq!(
            res,
            Err(RuntimeError::CallDepthExceeded(Budgets::default().max_call_depth))
        );
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .env("RPCQL_INTERP_STACK_PROBE", "1")
        .args([
            "--exact",
            "default_call_depth_budget_hits_error_before_stack_overflow",
            "--include-ignored",
        ])
        .output()
        .expect("spawn stack probe subprocess");
    assert!(
        out.status.success(),
        "expected CallDepthExceeded({}) without stack overflow; status={:?}\nstderr={}",
        Budgets::default().max_call_depth,
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

// ============================================================================
// eval_test, TestDbHost, eval_expr_standalone, format_value
// ============================================================================

struct RecordingHost {
    seeded: Vec<(String, usize)>,
    queries: Vec<String>,
    modifies: Vec<String>,
    fail_query: bool,
}

impl TestDbHost<MockScalar> for RecordingHost {
    fn exec_query(
        &mut self,
        _module: &rpcql_core::CompiledModule,
        query_name: &str,
        _args: Vec<Value<MockScalar>>,
    ) -> Result<Value<MockScalar>, String> {
        self.queries.push(query_name.to_string());
        if self.fail_query {
            Err("boom".to_string())
        } else {
            Ok(list(vec![]))
        }
    }

    fn exec_modify(
        &mut self,
        _module: &rpcql_core::CompiledModule,
        mod_name: &str,
        _args: Vec<Value<MockScalar>>,
    ) -> Result<Value<MockScalar>, String> {
        self.modifies.push(mod_name.to_string());
        Ok(int(1))
    }

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<MockScalar>)>>,
    ) -> Result<(), String> {
        self.seeded.push((table.to_string(), rows.len()));
        Ok(())
    }
}

#[test]
fn eval_test_assertions_bag_eq_assert_err_and_standalone_expr() {
    let src = r#"
import schema::tags;

fn double(x: int) -> int { x * 2 }
query all_tags() { tags.map(\t -> { tag_id: t.tag_id }) }
modify add_tag(id: int) { tags.insert({ tag_id: id, label: "x" }) }

suite s {
    test ok_case(n: int) {
        seed tags { { tag_id: 1, label: "a" } };
        let _ = all_tags();
        let cnt = add_tag(n);
        assert(cnt == 1, "expected 1");
        assert_eq((unknown : Maybe<int>), (unknown : Maybe<int>));
        assert_ne(1, 2);
        assert_bag_eq([1, 2, 1], [2, 1, 1]);
        assert_err(1 / 0);
        assert_err(assert(false));
    } params {
        "four": double(2),
    }

    test bad_bag() {
        assert_bag_eq([1, 1, 2], [1, 2, 2]);
    }

    test assert_unknown_fails() {
        assert((unknown : Maybe<bool>));
    }

    test assert_err_on_ok_fails() {
        assert_err(1 + 1);
    }

    test assert_err_does_not_swallow_budget() {
        assert_err({
            while true {}
            1
        });
    }

    test assert_err_catches_host_err() {
        assert_err(all_tags());
    }
}
"#;
    let plan = compile_for_tests(src, vec![], &NoopModuleLoader, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| {
            panic!(
                "compile_for_tests failed:\n{}",
                e.iter().map(|d| d.format(src)).collect::<Vec<_>>().join("\n")
            )
        });
    let suite = &plan.suites[0];
    let find_test = |name: &str| suite.tests.iter().find(|t| t.name == name).unwrap();

    let interp = Interpreter::new(&plan.module, &MockRuntime);

    // Evaluate standalone `params` expression calling module `fn`.
    let ok_t = find_test("ok_case");
    let arg = interp.eval_expr_standalone(&ok_t.cases[0].args[0]).unwrap();
    assert_eq!(arg, int(4));

    let mut host = RecordingHost {
        seeded: vec![],
        queries: vec![],
        modifies: vec![],
        fail_query: false,
    };
    interp.eval_test(ok_t, vec![arg], &mut host).unwrap();
    assert_eq!(host.seeded, vec![("tags".to_string(), 1)]);
    assert_eq!(host.queries, vec!["all_tags".to_string()]);
    assert_eq!(host.modifies, vec!["add_tag".to_string()]);

    assert!(matches!(
        interp.eval_test(find_test("bad_bag"), vec![], &mut host),
        Err(RuntimeError::AssertionFailed(_))
    ));
    assert!(matches!(
        interp.eval_test(find_test("assert_unknown_fails"), vec![], &mut host),
        Err(RuntimeError::AssertionFailed(_))
    ));
    assert!(matches!(
        interp.eval_test(find_test("assert_err_on_ok_fails"), vec![], &mut host),
        Err(RuntimeError::AssertionFailed(_))
    ));

    let tight = Interpreter::new(&plan.module, &MockRuntime).with_budgets(Budgets {
        max_steps: 50,
        ..Budgets::default()
    });
    assert_eq!(
        tight.eval_test(find_test("assert_err_does_not_swallow_budget"), vec![], &mut host),
        Err(RuntimeError::StepBudgetExceeded(50))
    );

    host.fail_query = true;
    interp
        .eval_test(find_test("assert_err_catches_host_err"), vec![], &mut host)
        .unwrap();

    // Spot-check `format_value` across compound shapes.
    assert_eq!(format_value::<MockScalar>(&Value::Unknown), "unknown");
    assert_eq!(format_value::<MockScalar>(&Value::Unit), "()");
    assert_eq!(
        format_value(&Value::Record(BTreeMap::from([("a".to_string(), int(1))]))),
        "{ a: Int(1) }"
    );
    assert_eq!(
        format_value(&Value::Enum {
            enum_id: rpcql_core::EnumId(0),
            variant: "V".to_string(),
            payload: EnumPayload::Struct(BTreeMap::from([("k".to_string(), bool_v(true))])),
        }),
        "V { k: Bool(true) }"
    );
}

#[test]
#[ignore = "BUG: subst::project_field rejects ScalarIrKind::If with InternalTypeError instead of projecting into both branches (rpcql-interp/src/subst.rs:233)"]
fn callback_project_field_from_if_record() {
    let src = r#"
import schema::users;
type UserRow = { id: int, user_id: int, name: string, active: bool, age: Maybe<int> };

query q() {
    let read_id: \UserRow -> int = \r -> r.id;
    users.map(\u -> { x: read_id(if u.active { u } else { u { id: 0 } }) })
}
"#;
    let out = run_query(src, "q", vec![]);
    let RelNodeKind::Map { proj, .. } = &out.graph.nodes[out.graph.root.0 as usize].kind else {
        panic!("expected Map");
    };
    assert_scalar_pure(proj);
}

#[test]
fn callback_zero_arg_and_closure_created_callback() {
    let src = r#"
import schema::users;

query q() {
    let c: \() -> int = \() -> 7;
    let thresh = 10;
    let mk = fn() -> \ { id: int, user_id: int, name: string, active: bool, age: Maybe<int> } -> bool {
        \u -> u.id > thresh
    };
    let pred = mk();
    users.filter(pred).map(\u -> { id: u.id, k: c() })
}
"#;
    let out = run_query(src, "q", vec![]);
    assert_eq!(out.params, vec![ParamValue::Scalar(MockScalar::Int(10))]);
}

#[test]
fn subst_inline_callback_arity_and_record_update_edge_cases() {
    use rpcql_core::{QueryParamIr, RecordType};
    use rpcql_interp::subst::{inline_callback, subst_scalar, AstBudget};
    use rpcql_interp::CallbackValue;
    use std::collections::HashMap;

    let cb = CallbackValue {
        param: QueryParamIr::Tuple(vec![RowId(0), RowId(1)]),
        body: ScalarIr {
            kind: ScalarIrKind::Literal(Literal::Int(1)),
            ty: Type::int(),
        },
    };
    let mut budget = AstBudget { used: 0, max: 100 };
    assert!(matches!(
        inline_callback(
            &cb,
            vec![ScalarIr {
                kind: ScalarIrKind::Literal(Literal::Int(0)),
                ty: Type::int(),
            }],
            &mut budget
        ),
        Err(RuntimeError::InternalTypeError(_))
    ));

    // Removed field projection fails cleanly.
    let base_rec_ty = Type::Record(RecordType::new(BTreeMap::from([
        ("a".to_string(), Type::int()),
        ("b".to_string(), Type::int()),
    ])));
    let removed = ScalarIr {
        kind: ScalarIrKind::RecordUpdate {
            base: Box::new(ScalarIr {
                kind: ScalarIrKind::Row(RowId(1)),
                ty: base_rec_ty.clone(),
            }),
            assigns: vec![],
            removes: vec!["a".to_string()],
            renames: vec![],
        },
        ty: Type::Record(RecordType::new(BTreeMap::from([("b".to_string(), Type::int())]))),
    };
    let col_a = ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(0),
            field: "a".to_string(),
        },
        ty: Type::int(),
    };
    let subst = HashMap::from([(RowId(0), removed)]);
    let mut b2 = AstBudget { used: 0, max: 100 };
    assert!(matches!(
        subst_scalar(&col_a, &subst, &mut b2),
        Err(RuntimeError::InternalTypeError(_))
    ));
}

#[test]
#[ignore = "BUG: subst::project_field falls through on renamed-away field `a` after `a => c` instead of returning InternalTypeError (rpcql-interp/src/subst.rs:266)"]
fn subst_project_field_rejects_renamed_away_field() {
    use rpcql_core::RecordType;
    use rpcql_interp::subst::{subst_scalar, AstBudget};
    use std::collections::HashMap;

    let base_rec_ty = Type::Record(RecordType::new(BTreeMap::from([
        ("a".to_string(), Type::int()),
        ("b".to_string(), Type::int()),
    ])));
    let renamed = ScalarIr {
        kind: ScalarIrKind::RecordUpdate {
            base: Box::new(ScalarIr {
                kind: ScalarIrKind::Row(RowId(1)),
                ty: base_rec_ty,
            }),
            assigns: vec![],
            removes: vec![],
            renames: vec![("a".to_string(), "c".to_string())],
        },
        ty: Type::Record(RecordType::new(BTreeMap::from([
            ("b".to_string(), Type::int()),
            ("c".to_string(), Type::int()),
        ]))),
    };
    let col_a = ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(0),
            field: "a".to_string(),
        },
        ty: Type::int(),
    };
    let subst = HashMap::from([(RowId(0), renamed)]);
    let mut b3 = AstBudget { used: 0, max: 100 };
    assert!(matches!(
        subst_scalar(&col_a, &subst, &mut b3),
        Err(RuntimeError::InternalTypeError(_))
    ));
}

#[test]
#[ignore = "BUG: MockRuntime::cmp_scalar returns HostError on Opaque timestamp even though MockDialect::is_orderable(\"timestamp\") is true (rpcql-interp/src/mock.rs:104)"]
fn mock_runtime_timestamp_ordering() {
    let m = compile_mod(
        r#"
fn lt_ts(a: string, b: string) -> bool {
    cast(a, timestamp) < cast(b, timestamp)
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("lt_ts", tuple(vec![str_v("2020-01-01"), str_v("2021-01-01")])),
        Ok(bool_v(true))
    );
}

#[test]
fn mod_plan_update_from_join_wildcard_on_conflict_rel_and_wrong_args() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::tags;

modify ufj_wild() {
    users.update_from_join(orders, \_ -> true, \(u, o) -> u { age: o.amount })
}

modify oc_rel(x: int) {
    tags.insert(tags.map(\t -> { tag_id: t.tag_id + x, label: t.label })).on_conflict()
}

modify del_returning() {
    users.filter(\u -> u.id == 1).delete().returning(\u -> { id: u.id })
}
"#;
    let m = compile_mod(src);
    let i = Interpreter::new(&m, &MockRuntime);

    let wild = run_modify(src, "ufj_wild", vec![]);
    let ModPlanKind::Update {
        from: Some(from),
        assignments,
        row,
        ..
    } = wild.plan.kind
    else {
        panic!("expected Update with from");
    };
    assert_ne!(row, from.source_row);
    assert!(matches!(
        &assignments[0].1.kind,
        ScalarIrKind::Col { row: r, field } if *r == from.source_row && field == "amount"
    ));

    let ocr = run_modify(src, "oc_rel", vec![int(5)]);
    assert_eq!(ocr.params, vec![ParamValue::Scalar(MockScalar::Int(5))]);
    assert!(matches!(
        ocr.plan.kind,
        ModPlanKind::InsertRel {
            on_conflict: Some(ref oc),
            ..
        } if oc.action == OnConflictAction::DoNothing
    ));

    let dr = run_modify(src, "del_returning", vec![]);
    assert!(matches!(dr.plan.kind, ModPlanKind::Delete { .. }));
    assert!(dr.plan.returning.is_some());

    assert_eq!(
        i.eval_modify("oc_rel", vec![]),
        Err(RuntimeError::WrongArgumentCount { expected: 1, found: 0 })
    );
}

#[test]
fn eval_cast_identities_and_aggregate_and_pointer_in_modify() {
    let m = compile_mod(
        r#"
import schema::orders;
import schema::users;

fn id_casts() -> (bool, int, float64, string) {
    (cast(true, bool), cast(5, int), cast(1.25, float64), cast("s", string))
}

query agg_all(bonus: int) {
    orders.aggregate(\o -> { n: count(), total: sum(o.amount), b: bonus })
}

modify ptr_filter_delete() {
    var q = users.filter(\u -> !u.active);
    let pq = &q;
    *pq = pq.filter(\u -> u.id > 0);
    q.delete().returning(\u -> { id: u.id })
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        i.eval_fn("id_casts", Value::Unit),
        Ok(tuple(vec![bool_v(true), int(5), float_v(1.25), str_v("s")]))
    );
    let aq = i.eval_query("agg_all", vec![int(3)]).unwrap();
    assert_graph_pure(&aq.graph);
    assert_eq!(aq.params, vec![ParamValue::Scalar(MockScalar::Int(3))]);

    let dm = i.eval_modify("ptr_filter_delete", vec![]).unwrap();
    assert_mod_pure(&dm.plan);
    assert!(matches!(dm.plan.kind, ModPlanKind::Delete { ref predicates, .. } if predicates.len() == 2));
    assert!(dm.plan.returning.is_some());
}

#[test]
#[ignore = "BUG: call_closure wraps captured locals in Slot::Val instead of Slot::Cell when escaped, failing on `&x` with InternalTypeError (rpcql-interp/src/eval.rs:611)"]
fn closure_taking_address_of_captured_var() {
    let m = compile_mod(
        r#"
fn test_cap_addr() -> int {
    var x = 10;
    let f = fn() -> int {
        let p = &x;
        *p = 20;
        x
    };
    f() + x
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    assert_eq!(i.eval_fn("test_cap_addr", Value::Unit), Ok(int(30)));
}

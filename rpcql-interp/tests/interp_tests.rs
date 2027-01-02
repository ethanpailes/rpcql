use rpcql_compiler::compile;
use rpcql_core::{
    BinOp, Catalog, Literal, MockDialect, ParamValue, RelGraph, RelNodeKind, ScalarIr,
    ScalarIrKind, TableSchema, Type,
};
use rpcql_interp::{Budgets, EnumPayload, EvalOutput, Interpreter, MockRuntime, MockScalar, RuntimeError, Value};
use std::collections::BTreeMap;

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
    cat
}

fn compile_mod(src: &str) -> rpcql_core::CompiledModule {
    compile(src, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| {
            panic!(
                "compile failed:\n{}",
                e.iter().map(|d| d.format(src)).collect::<Vec<_>>().join("\n")
            )
        })
        .module
}

fn run_query(src: &str, name: &str, args: Vec<Value<MockScalar>>) -> EvalOutput<MockScalar> {
    let m = compile_mod(src);
    let interp = Interpreter::new(&m, &MockRuntime);
    let out = interp
        .eval_query(name, args)
        .unwrap_or_else(|e| panic!("eval_query failed: {e}"));
    assert_graph_pure(&out.graph);
    out
}

fn assert_graph_pure(graph: &RelGraph) {
    for node in &graph.nodes {
        match &node.kind {
            RelNodeKind::Filter { pred, .. } => assert_scalar_pure(pred),
            RelNodeKind::Map { proj, .. }
            | RelNodeKind::GroupBy { proj, .. }
            | RelNodeKind::Aggregate { proj, .. } => assert_scalar_pure(proj),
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
        | ScalarIrKind::CallbackCall { .. }
        | ScalarIrKind::Tuple(_)
        | ScalarIrKind::TupleIndex { .. }
        | ScalarIrKind::Field { .. } => {
            panic!("un-eliminated staging node leaked into RelGraph: {s:?}");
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
        ScalarIrKind::HostCall { args, .. } => args.iter().for_each(assert_scalar_pure),
        ScalarIrKind::Agg { arg: Some(a), .. } => assert_scalar_pure(a),
        ScalarIrKind::RecordLit(fs) => fs.iter().for_each(|(_, e)| assert_scalar_pure(e)),
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            assert_scalar_pure(base);
            assigns.iter().for_each(|(_, e)| assert_scalar_pure(e));
        }
        _ => {}
    }
}

fn int(n: i64) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Int(n))
}
fn bool_v(b: bool) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Bool(b))
}
fn str_v(s: &str) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Str(s.to_string()))
}

#[test]
fn kleene_3vl_and_in_semantics() {
    let m = compile_mod(
        r#"
fn and3(a: Maybe<bool>, b: Maybe<bool>) -> Maybe<bool> { a && b }
fn or3(a: Maybe<bool>, b: Maybe<bool>) -> Maybe<bool> { a || b }
fn not3(a: Maybe<bool>) -> Maybe<bool> { !a }
fn coal(a: Maybe<int>, b: int) -> int { a ?? b }
fn is_unk(a: Maybe<int>) -> bool { is_unknown(a) }
fn in_list(x: Maybe<int>, xs: List<Maybe<int>>) -> Maybe<bool> { x in xs }
fn in_empty(x: Maybe<int>) -> Maybe<bool> { x in ([] : List<Maybe<int>>) }
fn short_circuit_and() -> bool { false && (1 / 0 == 0) }
fn short_circuit_or() -> bool { true || (1 / 0 == 0) }
fn short_circuit_coal() -> int { 7 ?? (1 / 0) }
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);

    // Kleene AND
    assert_eq!(i.eval_fn("and3", Value::Tuple(vec![bool_v(false), Value::Unknown])), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("and3", Value::Tuple(vec![Value::Unknown, bool_v(false)])), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("and3", Value::Tuple(vec![bool_v(true), Value::Unknown])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("and3", Value::Tuple(vec![Value::Unknown, Value::Unknown])), Ok(Value::Unknown));

    // Kleene OR
    assert_eq!(i.eval_fn("or3", Value::Tuple(vec![bool_v(true), Value::Unknown])), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("or3", Value::Tuple(vec![Value::Unknown, bool_v(true)])), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("or3", Value::Tuple(vec![bool_v(false), Value::Unknown])), Ok(Value::Unknown));

    // NOT, coalesce, is_unknown
    assert_eq!(i.eval_fn("not3", Value::Unknown), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("not3", bool_v(true)), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("coal", Value::Tuple(vec![Value::Unknown, int(42)])), Ok(int(42)));
    assert_eq!(i.eval_fn("coal", Value::Tuple(vec![int(5), int(42)])), Ok(int(5)));
    assert_eq!(i.eval_fn("is_unk", Value::Unknown), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("is_unk", int(1)), Ok(bool_v(false)));

    // SQL IN 3VL
    let list_with_unk = Value::List(vec![int(1), Value::Unknown, int(3)]);
    assert_eq!(i.eval_fn("in_list", Value::Tuple(vec![int(3), list_with_unk.clone()])), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("in_list", Value::Tuple(vec![int(2), list_with_unk])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("in_list", Value::Tuple(vec![Value::Unknown, Value::List(vec![int(1)])])), Ok(Value::Unknown));
    assert_eq!(i.eval_fn("in_empty", Value::Unknown), Ok(bool_v(false)));

    // Short-circuiting avoids division by zero
    assert_eq!(i.eval_fn("short_circuit_and", Value::Unit), Ok(bool_v(false)));
    assert_eq!(i.eval_fn("short_circuit_or", Value::Unit), Ok(bool_v(true)));
    assert_eq!(i.eval_fn("short_circuit_coal", Value::Unit), Ok(int(7)));
}

#[test]
fn value_semantics_and_capture_by_value_snapshot() {
    let m = compile_mod(
        r#"
struct Boxed { a: int }

fn no_alias() -> (int, int) {
    var s = Boxed { a: 1 };
    let t = s;
    s.a = 99;
    (t.a, s.a)
}

fn list_value_sem() -> (int, int) {
    let a = [1, 2];
    let b = append(a, 3);
    (len(a), len(b))
}

import schema::users;
query snapshot() {
    var x = 10;
    let q1 = users.filter(\u -> u.id == x);
    x = 20;
    let q2 = users.filter(\u -> u.id == x);
    q1.union_all(q2).map(\u -> { id: u.id })
}
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime);
    assert_eq!(interp.eval_fn("no_alias", Value::Unit), Ok(Value::Tuple(vec![int(1), int(99)])));
    assert_eq!(interp.eval_fn("list_value_sem", Value::Unit), Ok(Value::Tuple(vec![int(2), int(3)])));

    let out = interp.eval_query("snapshot", vec![]).unwrap();
    assert_eq!(
        out.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(10)),
            ParamValue::Scalar(MockScalar::Int(20)),
        ]
    );
    assert_graph_pure(&out.graph);
}

#[test]
fn match_guards_if_let_and_let_else() {
    let m = compile_mod(
        r#"
enum Mode {
    All,
    Min(int),
    Range { lo: int, hi: int },
}

fn classify(m: Mode, opt: Maybe<int>) -> int {
    let base = match m {
        Mode::All => 0,
        Mode::Min(x) if x > 100 => 100,
        Mode::Min(x) | Mode::Range { lo: x, .. } => x,
    };
    let bonus = match opt {
        unknown => 0,
        n => n * 2,
    };
    base + bonus
}

fn unwrap_or_neg(opt: Maybe<int>) -> int {
    let n = opt else {
        return -1;
    };
    n + 10
}

fn sum_until(xs: List<int>, stop: int) -> int {
    var total = 0;
    for x in xs {
        if x == stop { break; }
        if x < 0 { continue; }
        total = total + x;
    }
    total
}

fn make_min(x: int) -> Mode {
    let ctor = Mode::Min;
    ctor(x)
}
"#,
    );
    let i = Interpreter::new(&m, &MockRuntime);
    let eid = m.enums[0].id;
    let min_150 = Value::Enum {
        enum_id: eid,
        variant: "Min".to_string(),
        payload: EnumPayload::Tuple(vec![int(150)]),
    };
    let min_5 = Value::Enum {
        enum_id: eid,
        variant: "Min".to_string(),
        payload: EnumPayload::Tuple(vec![int(5)]),
    };
    let range = Value::Enum {
        enum_id: eid,
        variant: "Range".to_string(),
        payload: EnumPayload::Struct(BTreeMap::from([("lo".into(), int(7)), ("hi".into(), int(9))])),
    };

    assert_eq!(i.eval_fn("classify", Value::Tuple(vec![min_150, int(3)])), Ok(int(106)));
    assert_eq!(i.eval_fn("classify", Value::Tuple(vec![min_5.clone(), Value::Unknown])), Ok(int(5)));
    assert_eq!(i.eval_fn("classify", Value::Tuple(vec![range, int(1)])), Ok(int(9)));
    assert_eq!(i.eval_fn("unwrap_or_neg", Value::Unknown), Ok(int(-1)));
    assert_eq!(i.eval_fn("unwrap_or_neg", int(5)), Ok(int(15)));
    assert_eq!(
        i.eval_fn(
            "sum_until",
            Value::Tuple(vec![Value::List(vec![int(2), int(-5), int(3), int(99), int(100)]), int(99)])
        ),
        Ok(int(5))
    );
    assert_eq!(i.eval_fn("make_min", int(5)), Ok(min_5));
}

#[test]
fn dynamic_or_callback_beta_reduction_and_in_list_capture() {
    let src = r#"
import schema::users;

query find(names: List<string>, ids: List<int>) {
    var pred = \u -> false;
    for name in names {
        let prev = pred;
        pred = \u -> prev(u) || u.name == name;
    }
    users.map(\u -> { id: u.id, name: u.name }).filter(\u -> pred(u) && u.id in ids)
}
"#;
    let out = run_query(
        src,
        "find",
        vec![
            Value::List(vec![str_v("alice"), str_v("bob")]),
            Value::List(vec![int(1), int(2), int(3)]),
        ],
    );
    // Params: "alice" (0), "bob" (1), [1, 2, 3] (2)
    assert_eq!(
        out.params,
        vec![
            ParamValue::Scalar(MockScalar::Str("alice".into())),
            ParamValue::Scalar(MockScalar::Str("bob".into())),
            ParamValue::List(vec![
                Some(MockScalar::Int(1)),
                Some(MockScalar::Int(2)),
                Some(MockScalar::Int(3)),
            ]),
        ]
    );
    // Root node should be Filter whose predicate has `(false || u.name == $0 || u.name == $1) && u.id in $2`
    let root = &out.graph.nodes[out.graph.root.0 as usize];
    let RelNodeKind::Filter { row, pred, .. } = &root.kind else {
        panic!("expected Filter root, got {:?}", root.kind);
    };
    let ScalarIrKind::Binary {
        op: BinOp::And,
        left,
        right,
    } = &pred.kind
    else {
        panic!("expected And, got {:?}", pred.kind);
    };
    assert!(matches!(right.kind, ScalarIrKind::InParam { param: 2, .. }));
    // Verify all Col nodes inside the beta-reduced OR tree share the Filter's `row` RowId!
    fn check_cols_use_row(s: &ScalarIr, expected: rpcql_core::RowId) {
        match &s.kind {
            ScalarIrKind::Col { row, .. } => assert_eq!(*row, expected),
            ScalarIrKind::Binary { left, right, .. } => {
                check_cols_use_row(left, expected);
                check_cols_use_row(right, expected);
            }
            ScalarIrKind::Literal(Literal::Bool(false)) | ScalarIrKind::Param(_) => {}
            other => panic!("unexpected node: {other:?}"),
        }
    }
    check_cols_use_row(left, *row);
}

#[test]
fn join_aligns_predicate_and_projection_row_ids_and_shares_dag_nodes() {
    let src = r#"
import schema::users;
import schema::orders;

query q() {
    let active = users.filter(\u -> u.active);
    let self_union = active.union(active);
    self_union.left_join(
        orders,
        \(a, b) -> a.id == b.user_id,
        \(u, o) -> { name: u.name, amount: o.amount },
    )
}
"#;
    let out = run_query(src, "q", vec![]);
    let root = &out.graph.nodes[out.graph.root.0 as usize];
    let RelNodeKind::Join {
        left,
        left_row,
        right_row,
        proj: Some(proj),
        ..
    } = &root.kind
    else {
        panic!("expected Join root");
    };
    // Verify DAG sharing: `active.union(active)` references the exact same RelId twice.
    let union_node = &out.graph.nodes[left.0 as usize];
    match &union_node.kind {
        RelNodeKind::SetOp { left: l, right: r, .. } => assert_eq!(l, r),
        other => panic!("expected SetOp, got {other:?}"),
    }
    // Verify projection uses the same `left_row` / `right_row` as the predicate.
    let ScalarIrKind::RecordLit(fields) = &proj.kind else {
        panic!("expected RecordLit");
    };
    assert!(matches!(&fields[0].1.kind, ScalarIrKind::Col { row, field } if row == left_row && field == "name"));
    assert!(matches!(&fields[1].1.kind, ScalarIrKind::Col { row, field } if row == right_row && field == "amount"));
}

#[test]
fn runtime_errors_and_budgets() {
    let m = compile_mod(
        r#"
import schema::users;

query neg_lim(n: int) { users.map(\u -> { id: u.id }).limit(n) }
query neg_off(n: int) { users.map(\u -> { id: u.id }).offset(n) }

fn div_zero() -> int { 10 / 0 }

fn spin() -> int {
    while true {}
    0
}

fn recurse(n: int) -> int { recurse(n + 1) }

query blowup() {
    var f = \u -> u.id;
    var i = 0;
    while i < 20 {
        let prev = f;
        f = \u -> prev(u) + prev(u);
        i = i + 1;
    }
    users.filter(\u -> f(u) > 0).map(\u -> { id: u.id })
}
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_steps: 500,
        max_call_depth: 16,
        max_ast_nodes: 200,
        max_arena_cells: 100,
        ..Budgets::default()
    });

    assert_eq!(interp.eval_query("neg_lim", vec![int(-1)]), Err(RuntimeError::NegativeLimit(-1)));
    assert_eq!(interp.eval_query("neg_off", vec![int(-5)]), Err(RuntimeError::NegativeOffset(-5)));
    assert_eq!(interp.eval_fn("div_zero", Value::Unit), Err(RuntimeError::DivisionByZero));
    assert_eq!(interp.eval_fn("spin", Value::Unit), Err(RuntimeError::StepBudgetExceeded(500)));
    assert_eq!(interp.eval_fn("recurse", int(0)), Err(RuntimeError::CallDepthExceeded(16)));
    assert_eq!(interp.eval_query("blowup", vec![]), Err(RuntimeError::AstNodeBudgetExceeded(200)));
}

#[test]
fn pointers_arena_and_aliasing() {
    let m = compile_mod(
        r#"
struct Pair { a: int, b: int }
struct Node { val: int, next: Maybe<*Node> }
enum Expr { Lit(int), Add(Expr, Expr) }

fn make_counter(start: int) -> *int {
    var x = start;
    &x
}

fn inc(p: *int) {
    *p = *p + 1;
}

fn test_aliasing() -> (int, int, int, int) {
    var x = 1;
    let copy = x;
    let p = &x;
    inc(p);
    let escaped = make_counter(10);
    inc(escaped);

    var s = Pair { a: 5, b: 6 };
    let pa = &s.a;
    *pa = 50;

    let anon = &Pair { a: 7, b: 8 };
    anon.b = 80;
    (copy, x, *escaped, s.a + anon.b)
}

fn test_identity_and_cycle() -> (bool, bool, bool, int) {
    var s = Pair { a: 1, b: 2 };
    let eq_same = &s.a == &s.a;
    let eq_diff = &s.a == &s.b;
    let eq_anon = &1 == &1;

    let a = &Node { val: 10, next: unknown };
    let b = &Node { val: 20, next: a };
    a.next = b;
    let cyc_val = if let n = a.next {
        if let back = n.next { back.val } else { -1 }
    } else {
        -1
    };
    (eq_same, eq_diff, eq_anon, cyc_val)
}

fn eval_tree(e: Expr) -> int {
    match e {
        Expr::Lit(n) => n,
        Expr::Add(l, r) => eval_tree(l) + eval_tree(r),
    }
}

fn test_recursive_enum() -> int {
    eval_tree(Expr::Add(Expr::Lit(3), Expr::Add(Expr::Lit(4), Expr::Lit(5))))
}

import schema::users;

fn filter_active(q: *typeof(users)) {
    *q = q.filter(\u -> u.active);
}

query ptr_capture() {
    var q = users;
    filter_active(&q);
    var min_id = 10;
    let p = &min_id;
    let q1 = q.filter(\u -> u.id >= *p);
    *p = 99;
    var ids = [1, 2];
    let ip = &ids;
    let q2 = q.filter(\u -> u.id >= *p && u.id in *ip);
    q1.union_all(q2).map(\u -> { id: u.id })
}

fn alloc_loop() {
    var i = 0;
    while i < 100 {
        let _p = &Pair { a: i, b: i };
        i = i + 1;
    }
}
"#,
    );
    let interp = Interpreter::new(&m, &MockRuntime);
    assert_eq!(
        interp.eval_fn("test_aliasing", Value::Unit),
        Ok(Value::Tuple(vec![int(1), int(2), int(11), int(130)]))
    );
    assert_eq!(
        interp.eval_fn("test_identity_and_cycle", Value::Unit),
        Ok(Value::Tuple(vec![bool_v(true), bool_v(false), bool_v(false), int(10)]))
    );
    assert_eq!(interp.eval_fn("test_recursive_enum", Value::Unit), Ok(int(12)));

    let out = interp.eval_query("ptr_capture", vec![]).unwrap();
    assert_graph_pure(&out.graph);
    assert_eq!(
        out.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(10)),
            ParamValue::Scalar(MockScalar::Int(99)),
            ParamValue::List(vec![Some(MockScalar::Int(1)), Some(MockScalar::Int(2))]),
        ]
    );

    let tight = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_steps: 100_000,
        max_call_depth: 16,
        max_ast_nodes: 1000,
        max_arena_cells: 5,
        ..Budgets::default()
    });
    assert_eq!(
        tight.eval_fn("alloc_loop", Value::Unit),
        Err(RuntimeError::ArenaBudgetExceeded(5))
    );
}

#[test]
fn eval_query_value_preserves_declaration_order_and_enforces_query_budget() {
    let src = r#"
import schema::users;
import schema::orders;

struct Ordered {
    z_first: rel { order_id: int },
    m_second: First<{ id: int }>,
    a_third: One<{ id: int }>,
}

query ordered() -> Ordered {
    Ordered {
        a_third: users.filter(\u -> u.id == 1).map(\u -> { id: u.id }).one(),
        m_second: users.map(\u -> { id: u.id }).first(),
        z_first: orders.map(\o -> { order_id: o.order_id }),
    }
}
"#;
    let m = compile_mod(src);
    let interp = Interpreter::new(&m, &MockRuntime);
    let out = interp.eval_query_value("ordered", vec![]).unwrap();
    assert_eq!(out.queries.len(), 3);
    assert_eq!(out.queries[0].cardinality, rpcql_core::RowCardinality::Many);
    assert_eq!(out.queries[1].cardinality, rpcql_core::RowCardinality::Optional);
    assert_eq!(out.queries[2].cardinality, rpcql_core::RowCardinality::One);

    // Slot 0 must be `orders` (`z_first`), slots 1 and 2 must be `users`.
    let slot_table = |idx: usize| -> String {
        let graph = &out.queries[idx].graph;
        let mut cur = graph.root;
        loop {
            match &graph.nodes[cur.0 as usize].kind {
                RelNodeKind::Scan { table } => return table.clone(),
                RelNodeKind::Filter { input, .. }
                | RelNodeKind::Map { input, .. }
                | RelNodeKind::Limit { input, .. } => cur = *input,
                other => panic!("unexpected node: {other:?}"),
            }
        }
    };
    assert_eq!(slot_table(0), "orders");
    assert_eq!(slot_table(1), "users");
    assert_eq!(slot_table(2), "users");

    match &out.template {
        rpcql_interp::ResultTemplate::Struct { fields, .. } => {
            assert_eq!(fields[0], ("z_first".to_string(), rpcql_interp::ResultTemplate::Query(0)));
            assert_eq!(fields[1], ("m_second".to_string(), rpcql_interp::ResultTemplate::Query(1)));
            assert_eq!(fields[2], ("a_third".to_string(), rpcql_interp::ResultTemplate::Query(2)));
        }
        other => panic!("expected struct template, got {other:?}"),
    }

    let tight = Interpreter::new(&m, &MockRuntime).with_budgets(Budgets {
        max_queries: 2,
        ..Budgets::default()
    });
    assert_eq!(
        tight.eval_query_value("ordered", vec![]),
        Err(RuntimeError::QueryBudgetExceeded(2))
    );
}

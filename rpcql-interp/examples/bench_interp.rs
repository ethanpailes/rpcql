//! Interpreter execution speed benchmarks for `rpcql-interp` (suite `interp`).
//! See `benchmarks/README.md` for the output contract and invocation flags.

#[path = "../../benchmarks/harness.rs"]
mod harness;

use rpcql_compiler::compile;
use rpcql_core::{
    Catalog, CompiledModule, MockDialect, ModPlanKind, ParamValue, RelGraph, RelNodeKind,
    RowCardinality, ScalarIr, ScalarIrKind, TableSchema, Type,
};
use rpcql_interp::{
    EnumPayload, EnumTemplatePayload, EvalModOutput, EvalOutput, EvalValueOutput, Interpreter,
    MockRuntime, MockScalar, ResultTemplate, Value,
};
use std::collections::BTreeMap;

fn main() {
    let mut suite = harness::Suite::from_args("interp");
    let catalog = bench_catalog();

    bench_loops(&mut suite, &catalog);
    bench_calls(&mut suite, &catalog);
    bench_lists(&mut suite, &catalog);
    bench_adts(&mut suite, &catalog);
    bench_logic(&mut suite, &catalog);
    bench_pointers(&mut suite, &catalog);
    bench_callbacks(&mut suite, &catalog);
    bench_relgraph(&mut suite, &catalog);
    bench_query_value(&mut suite, &catalog);
    bench_modplan(&mut suite, &catalog);
    bench_casts(&mut suite, &catalog);
}

fn bench_catalog() -> Catalog {
    let mut cat = Catalog::new();
    cat.add_table(TableSchema::new(
        "users",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
            ("email".to_string(), Type::scalar("string")),
            ("region".to_string(), Type::maybe(Type::scalar("string"))),
            ("tier".to_string(), Type::scalar("string")),
            ("active".to_string(), Type::bool()),
            ("score".to_string(), Type::int()),
            ("age".to_string(), Type::maybe(Type::int())),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "orders",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("user_id".to_string(), Type::int()),
            ("status".to_string(), Type::scalar("string")),
            ("amount".to_string(), Type::int()),
            ("discount".to_string(), Type::int()),
            ("note".to_string(), Type::maybe(Type::scalar("string"))),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "order_updates",
        BTreeMap::from([
            ("order_id".to_string(), Type::int()),
            ("new_status".to_string(), Type::scalar("string")),
            ("new_amount".to_string(), Type::int()),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "bans",
        BTreeMap::from([
            ("user_id".to_string(), Type::int()),
            ("reason".to_string(), Type::scalar("string")),
        ]),
    ));
    cat
}

fn compile_mod(src: &str, catalog: &Catalog) -> CompiledModule {
    compile(src, catalog, &MockDialect)
        .unwrap_or_else(|errs| {
            panic!(
                "compile failed:\n{}",
                errs.iter()
                    .map(|d| d.format(src))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .module
}

fn int_v(n: i64) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Int(n))
}

fn bool_v(b: bool) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Bool(b))
}

fn str_v(s: &str) -> Value<MockScalar> {
    Value::Scalar(MockScalar::Str(s.to_string()))
}

fn int_list(n: i64, start: i64) -> Value<MockScalar> {
    Value::List((start..start + n).map(int_v).collect())
}

fn eval_fn_ok(
    interp: &Interpreter<'_, MockRuntime>,
    name: &str,
    arg: Value<MockScalar>,
) -> Value<MockScalar> {
    interp
        .eval_fn(name, arg)
        .unwrap_or_else(|e| panic!("eval_fn({name}) failed: {e}"))
}

fn eval_query_ok(
    interp: &Interpreter<'_, MockRuntime>,
    name: &str,
    args: Vec<Value<MockScalar>>,
) -> EvalOutput<MockScalar> {
    interp
        .eval_query(name, args)
        .unwrap_or_else(|e| panic!("eval_query({name}) failed: {e}"))
}

fn eval_query_value_ok(
    interp: &Interpreter<'_, MockRuntime>,
    name: &str,
    args: Vec<Value<MockScalar>>,
) -> EvalValueOutput<MockScalar> {
    interp
        .eval_query_value(name, args)
        .unwrap_or_else(|e| panic!("eval_query_value({name}) failed: {e}"))
}

fn eval_modify_ok(
    interp: &Interpreter<'_, MockRuntime>,
    name: &str,
    args: Vec<Value<MockScalar>>,
) -> EvalModOutput<MockScalar> {
    interp
        .eval_modify(name, args)
        .unwrap_or_else(|e| panic!("eval_modify({name}) failed: {e}"))
}

fn count_scalar_nodes(s: &ScalarIr) -> usize {
    1 + match &s.kind {
        ScalarIrKind::Literal(_)
        | ScalarIrKind::Col { .. }
        | ScalarIrKind::Row(_)
        | ScalarIrKind::Capture(_)
        | ScalarIrKind::Param(_) => 0,
        ScalarIrKind::Unary { expr, .. }
        | ScalarIrKind::IsUnknown(expr)
        | ScalarIrKind::Cast { expr, .. }
        | ScalarIrKind::InCapture { expr, .. }
        | ScalarIrKind::InParam { expr, .. } => count_scalar_nodes(expr),
        ScalarIrKind::Binary { left, right, .. } => {
            count_scalar_nodes(left) + count_scalar_nodes(right)
        }
        ScalarIrKind::InList { expr, items } => {
            count_scalar_nodes(expr) + items.iter().map(count_scalar_nodes).sum::<usize>()
        }
        ScalarIrKind::If {
            cond,
            then_expr,
            else_expr,
        } => count_scalar_nodes(cond) + count_scalar_nodes(then_expr) + count_scalar_nodes(else_expr),
        ScalarIrKind::HostCall { args, .. }
        | ScalarIrKind::CallbackCall { args, .. }
        | ScalarIrKind::WindowCall { args, .. }
        | ScalarIrKind::Tuple(args) => args.iter().map(count_scalar_nodes).sum(),
        ScalarIrKind::TupleIndex { expr, .. } | ScalarIrKind::Field { expr, .. } => {
            count_scalar_nodes(expr)
        }
        ScalarIrKind::Agg { arg: Some(a), .. } => count_scalar_nodes(a),
        ScalarIrKind::Agg { arg: None, .. } => 0,
        ScalarIrKind::RecordLit(fs) => fs.iter().map(|(_, e)| count_scalar_nodes(e)).sum(),
        ScalarIrKind::RecordUpdate { base, assigns, .. } => {
            count_scalar_nodes(base) + assigns.iter().map(|(_, e)| count_scalar_nodes(e)).sum::<usize>()
        }
    }
}

fn assert_graph_pure(graph: &RelGraph) {
    fn check(s: &ScalarIr) {
        match &s.kind {
            ScalarIrKind::Capture(_)
            | ScalarIrKind::InCapture { .. }
            | ScalarIrKind::CallbackCall { .. }
            | ScalarIrKind::Tuple(_)
            | ScalarIrKind::TupleIndex { .. }
            | ScalarIrKind::Field { .. } => {
                panic!("un-eliminated staging node in RelGraph: {s:?}");
            }
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. }
            | ScalarIrKind::InParam { expr, .. } => check(expr),
            ScalarIrKind::Binary { left, right, .. } => {
                check(left);
                check(right);
            }
            ScalarIrKind::InList { expr, items } => {
                check(expr);
                items.iter().for_each(check);
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                check(cond);
                check(then_expr);
                check(else_expr);
            }
            ScalarIrKind::HostCall { args, .. } | ScalarIrKind::WindowCall { args, .. } => {
                args.iter().for_each(check);
            }
            ScalarIrKind::Agg { arg: Some(a), .. } => check(a),
            ScalarIrKind::RecordLit(fs) => fs.iter().for_each(|(_, e)| check(e)),
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                check(base);
                assigns.iter().for_each(|(_, e)| check(e));
            }
            ScalarIrKind::Literal(_)
            | ScalarIrKind::Col { .. }
            | ScalarIrKind::Row(_)
            | ScalarIrKind::Param(_)
            | ScalarIrKind::Agg { arg: None, .. } => {}
        }
    }

    for node in &graph.nodes {
        match &node.kind {
            RelNodeKind::Filter { pred, .. } => check(pred),
            RelNodeKind::Map { proj, .. }
            | RelNodeKind::GroupBy { proj, .. }
            | RelNodeKind::Aggregate { proj, .. }
            | RelNodeKind::Window { proj, .. } => check(proj),
            RelNodeKind::Join { pred, proj, .. } => {
                if let Some(p) = pred {
                    check(p);
                }
                if let Some(p) = proj {
                    check(p);
                }
            }
            RelNodeKind::Scan { .. }
            | RelNodeKind::Sort { .. }
            | RelNodeKind::Limit { .. }
            | RelNodeKind::Offset { .. }
            | RelNodeKind::Distinct { .. }
            | RelNodeKind::SetOp { .. } => {}
        }
    }
}

fn bench_loops(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
fn while_sum(n: int) -> int {
    var i = 0;
    var acc = 0;
    while i < n {
        acc = acc + i;
        i = i + 1;
    }
    acc
}

fn for_sum(xs: List<int>) -> int {
    var acc = 0;
    for x in xs {
        acc = acc + x;
    }
    acc
}

fn for_branch_sum(xs: List<int>, stop: int) -> int {
    var acc = 0;
    for x in xs {
        if x == stop {
            break;
        }
        if x % 3 == 0 {
            continue;
        }
        acc = acc + x;
    }
    acc
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    for (n, expected) in [(100_i64, 4_950_i64), (1_000, 499_500)] {
        let name = format!("loop/while_sum/{n}");
        if suite.enabled(&name) {
            assert_eq!(eval_fn_ok(&interp, "while_sum", int_v(n)), int_v(expected));
        }
        suite.bench(&name, &format!("{n} iterations"), || {
            eval_fn_ok(&interp, "while_sum", int_v(n))
        });
    }

    for (n, expected) in [(100_i64, 4_950_i64), (1_000, 499_500)] {
        let name = format!("loop/for_sum/{n}");
        let xs = int_list(n, 0);
        if suite.enabled(&name) {
            assert_eq!(eval_fn_ok(&interp, "for_sum", xs.clone()), int_v(expected));
        }
        let mut ctx = (&interp, xs);
        suite.bench_with(
            &name,
            &format!("{n} elements"),
            &mut ctx,
            |(_, xs)| xs.clone(),
            |(interp, _), input| eval_fn_ok(interp, "for_sum", input),
            |_, _| {},
        );
    }

    let name = "loop/for_branch_sum/1000";
    let xs = int_list(1_200, 1);
    let stop = 1_001_i64;
    let expected: i64 = (1..stop).filter(|x| x % 3 != 0).sum();
    let arg = Value::Tuple(vec![xs, int_v(stop)]);
    if suite.enabled(name) {
        assert_eq!(
            eval_fn_ok(&interp, "for_branch_sum", arg.clone()),
            int_v(expected)
        );
    }
    let mut ctx = (&interp, arg);
    suite.bench_with(
        name,
        "1000 visited with continue and break",
        &mut ctx,
        |(_, arg)| arg.clone(),
        |(interp, _), input| eval_fn_ok(interp, "for_branch_sum", input),
        |_, _| {},
    );
}

fn bench_calls(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
enum Expr {
    Lit(int),
    Add(Expr, Expr),
}

fn noop() {}

fn sum_down(n: int) -> int {
    if n <= 0 {
        0
    } else {
        n + sum_down(n - 1)
    }
}

fn fib(n: int) -> int {
    if n <= 1 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

fn build_tree(depth: int, seed: int) -> Expr {
    if depth <= 0 {
        Expr::Lit(seed)
    } else {
        Expr::Add(
            build_tree(depth - 1, seed * 2 + 1),
            build_tree(depth - 1, seed * 2 + 2),
        )
    }
}

fn eval_tree(e: Expr) -> int {
    match e {
        Expr::Lit(n) => n,
        Expr::Add(l, r) => eval_tree(l) + eval_tree(r),
    }
}

fn tree_roundtrip(depth: int) -> int {
    eval_tree(build_tree(depth, 0))
}

fn closure_loop(n: int, step: int) -> int {
    let bump = fn(x: int) -> int { x + step };
    var i = 0;
    var acc = 0;
    while i < n {
        acc = bump(acc);
        i = i + 1;
    }
    acc
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("call/noop") {
        assert_eq!(eval_fn_ok(&interp, "noop", Value::Unit), Value::Unit);
    }
    suite.bench("call/noop", "empty fn entrypoint", || {
        eval_fn_ok(&interp, "noop", Value::Unit)
    });

    if suite.enabled("call/recurse_linear/100") {
        assert_eq!(
            eval_fn_ok(&interp, "sum_down", int_v(100)),
            int_v(5_050)
        );
    }
    suite.bench(
        "call/recurse_linear/100",
        "depth 101 within default max_call_depth 128",
        || eval_fn_ok(&interp, "sum_down", int_v(100)),
    );

    if suite.enabled("call/recurse_fib/15") {
        assert_eq!(eval_fn_ok(&interp, "fib", int_v(15)), int_v(610));
    }
    suite.bench("call/recurse_fib/15", "1973 recursive calls", || {
        eval_fn_ok(&interp, "fib", int_v(15))
    });

    // At depth 7, the 128 leaves hold heap-indexed values 127..=254.
    let expected_tree: i64 = (127..=254).sum();
    if suite.enabled("call/recurse_tree/7") {
        assert_eq!(
            eval_fn_ok(&interp, "tree_roundtrip", int_v(7)),
            int_v(expected_tree)
        );
    }
    suite.bench(
        "call/recurse_tree/7",
        "build and eval 255-node recursive enum tree",
        || eval_fn_ok(&interp, "tree_roundtrip", int_v(7)),
    );

    if suite.enabled("call/closure_loop/200") {
        assert_eq!(
            eval_fn_ok(&interp, "closure_loop", Value::Tuple(vec![int_v(200), int_v(3)])),
            int_v(600)
        );
    }
    suite.bench(
        "call/closure_loop/200",
        "200 capturing script lambda invocations",
        || eval_fn_ok(&interp, "closure_loop", Value::Tuple(vec![int_v(200), int_v(3)])),
    );
}

fn bench_lists(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
fn build_append(n: int) -> List<int> {
    var xs = ([] : List<int>);
    var i = 0;
    while i < n {
        xs = append(xs, i);
        i = i + 1;
    }
    xs
}

fn append_one(xs: List<int>, x: int) -> List<int> {
    append(xs, x)
}

fn concat_two(xs: List<int>, ys: List<int>) -> List<int> {
    concat(xs, ys)
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    for n in [10_i64, 100, 1_000] {
        let name = format!("list/build_append/{n}");
        if suite.enabled(&name) {
            let out = eval_fn_ok(&interp, "build_append", int_v(n));
            assert_eq!(out, int_list(n, 0));
        }
        suite.bench(
            &name,
            &format!("append {n} ints into empty list"),
            || eval_fn_ok(&interp, "build_append", int_v(n)),
        );
    }

    for n in [10_i64, 100, 1_000] {
        let name = format!("list/append/{n}");
        let arg = Value::Tuple(vec![int_list(n, 0), int_v(n)]);
        if suite.enabled(&name) {
            let out = eval_fn_ok(&interp, "append_one", arg.clone());
            match out {
                Value::List(vs) => {
                    assert_eq!(vs.len(), (n + 1) as usize);
                    assert_eq!(vs.last(), Some(&int_v(n)));
                }
                other => panic!("expected List, got {other:?}"),
            }
        }
        let mut ctx = (&interp, arg);
        suite.bench_with(
            &name,
            &format!("single append onto {n}-element list"),
            &mut ctx,
            |(_, arg)| arg.clone(),
            |(interp, _), input| eval_fn_ok(interp, "append_one", input),
            |_, _| {},
        );
    }

    for n in [10_i64, 100, 1_000] {
        let name = format!("list/concat/{n}");
        let arg = Value::Tuple(vec![int_list(n, 0), int_list(n, n)]);
        if suite.enabled(&name) {
            let out = eval_fn_ok(&interp, "concat_two", arg.clone());
            match out {
                Value::List(vs) => {
                    assert_eq!(vs.len(), (n * 2) as usize);
                    assert_eq!(vs.last(), Some(&int_v(n * 2 - 1)));
                }
                other => panic!("expected List, got {other:?}"),
            }
        }
        let mut ctx = (&interp, arg);
        suite.bench_with(
            &name,
            &format!("concat two {n}-element lists"),
            &mut ctx,
            |(_, arg)| arg.clone(),
            |(interp, _), input| eval_fn_ok(interp, "concat_two", input),
            |_, _| {},
        );
    }
}

fn bench_adts(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
struct Point {
    x: int,
    y: int,
    weight: int,
    active: bool,
}

enum Rule {
    All,
    Exact(int),
    Pair(int, int),
    Range { lo: int, hi: int, bias: int },
}

fn struct_loop(n: int) -> int {
    var i = 0;
    var acc = 0;
    var p = Point { x: 1, y: 2, weight: 3, active: true };
    while i < n {
        let snap = p;
        p.x = snap.x + 1;
        p.y = snap.y + snap.weight;
        let next = Point { x: p.x, y: p.y, weight: (i % 5) + 1, active: i % 2 == 0 };
        acc = acc + next.x + snap.y;
        p = next;
        i = i + 1;
    }
    acc
}

fn dispatch_plain(rules: List<Rule>) -> int {
    var acc = 0;
    for r in rules {
        let v = match r {
            Rule::All => 1,
            Rule::Exact(x) => x * 2,
            Rule::Pair(a, b) => a + b * 3,
            Rule::Range { lo, hi, bias } => (hi - lo) + bias,
        };
        acc = acc + v;
    }
    acc
}

fn dispatch_guards(rules: List<Rule>) -> int {
    var acc = 0;
    for r in rules {
        let v = match r {
            Rule::Range { lo, hi, .. } if lo > hi => -1,
            Rule::Range { lo, hi, bias } if hi - lo > 500 => bias + 100,
            Rule::Range { lo, hi, bias } if bias < 0 => lo + hi,
            Rule::Exact(x) if x > 1000 => x,
            Rule::Exact(x) if x < 0 => 0 - x,
            Rule::Pair(a, b) if a == b => a * 4,
            Rule::Pair(a, b) if a > b => a - b,
            Rule::Exact(x) | Rule::Pair(x, _) | Rule::Range { lo: x, .. } => x + 7,
            Rule::All => 3,
        };
        acc = acc + v;
    }
    acc
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("adt/struct_loop/200") {
        let mut x = 1_i64;
        let mut y = 2_i64;
        let mut weight = 3_i64;
        let mut acc = 0_i64;
        for i in 0..200_i64 {
            let snap_x = x;
            let snap_y = y;
            let snap_w = weight;
            x = snap_x + 1;
            y = snap_y + snap_w;
            weight = (i % 5) + 1;
            acc += x + snap_y;
        }
        assert_eq!(eval_fn_ok(&interp, "struct_loop", int_v(200)), int_v(acc));
    }
    suite.bench(
        "adt/struct_loop/200",
        "200 struct copies, field updates, and reads",
        || eval_fn_ok(&interp, "struct_loop", int_v(200)),
    );

    let rule_id = module
        .enums
        .iter()
        .find(|e| e.name == "Rule")
        .expect("Rule enum")
        .id;
    let rules_vec: Vec<Value<MockScalar>> = (0..200_i64)
        .map(|i| match i % 4 {
            0 => Value::Enum {
                enum_id: rule_id,
                variant: "All".to_string(),
                payload: EnumPayload::Unit,
            },
            1 => Value::Enum {
                enum_id: rule_id,
                variant: "Exact".to_string(),
                payload: EnumPayload::Tuple(vec![int_v(i)]),
            },
            2 => Value::Enum {
                enum_id: rule_id,
                variant: "Pair".to_string(),
                payload: EnumPayload::Tuple(vec![int_v(i), int_v(i + 5)]),
            },
            _ => Value::Enum {
                enum_id: rule_id,
                variant: "Range".to_string(),
                payload: EnumPayload::Struct(BTreeMap::from([
                    ("lo".to_string(), int_v(i)),
                    ("hi".to_string(), int_v(i + 20)),
                    ("bias".to_string(), int_v(i % 7)),
                ])),
            },
        })
        .collect();
    let expected_plain: i64 = (0..200_i64)
        .map(|i| match i % 4 {
            0 => 1,
            1 => i * 2,
            2 => i + (i + 5) * 3,
            _ => 20 + (i % 7),
        })
        .sum();
    let expected_guards: i64 = (0..200_i64)
        .map(|i| match i % 4 {
            0 => 3,
            _ => i + 7,
        })
        .sum();
    let rules = Value::List(rules_vec);

    if suite.enabled("adt/match_enum/200") {
        assert_eq!(
            eval_fn_ok(&interp, "dispatch_plain", rules.clone()),
            int_v(expected_plain)
        );
    }
    let mut plain_ctx = (&interp, rules.clone());
    suite.bench_with(
        "adt/match_enum/200",
        "200 enum matches across unit, tuple, and struct variants",
        &mut plain_ctx,
        |(_, rules)| rules.clone(),
        |(interp, _), input| eval_fn_ok(interp, "dispatch_plain", input),
        |_, _| {},
    );

    if suite.enabled("adt/match_guards/200") {
        assert_eq!(
            eval_fn_ok(&interp, "dispatch_guards", rules.clone()),
            int_v(expected_guards)
        );
    }
    let mut guard_ctx = (&interp, rules);
    suite.bench_with(
        "adt/match_guards/200",
        "200 matches exercising failing guards and or-pattern fallthrough",
        &mut guard_ctx,
        |(_, rules)| rules.clone(),
        |(interp, _), input| eval_fn_ok(interp, "dispatch_guards", input),
        |_, _| {},
    );
}

fn bench_logic(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
fn kleene_matrix(n: int) -> int {
    let t: Maybe<bool> = true;
    let f: Maybe<bool> = false;
    let u: Maybe<bool> = unknown;
    var i = 0;
    var acc = 0;
    while i < n {
        if match f && u { false => true, _ => false } { acc = acc + 1; }
        if match u && f { false => true, _ => false } { acc = acc + 1; }
        if is_unknown(t && u) { acc = acc + 1; }
        if match t || u { true => true, _ => false } { acc = acc + 1; }
        if match u || t { true => true, _ => false } { acc = acc + 1; }
        if is_unknown(f || u) { acc = acc + 1; }
        if is_unknown(!u) { acc = acc + 1; }
        if is_unknown(u == t) { acc = acc + 1; }
        i = i + 1;
    }
    acc
}

fn coalesce_loop(n: int) -> int {
    let a: Maybe<int> = unknown;
    let b: Maybe<int> = unknown;
    let c: Maybe<int> = 7;
    var i = 0;
    var acc = 0;
    while i < n {
        let cur: Maybe<int> = if i % 3 == 0 { unknown } else { i };
        let v = cur ?? a ?? b ?? c ?? 99;
        acc = acc + v;
        i = i + 1;
    }
    acc
}

fn in_list(x: int, xs: List<int>) -> bool {
    x in xs
}

fn in_list_maybe(x: Maybe<int>, xs: List<Maybe<int>>) -> Maybe<bool> {
    x in xs
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("logic/kleene_3vl/200") {
        assert_eq!(
            eval_fn_ok(&interp, "kleene_matrix", int_v(200)),
            int_v(1_600)
        );
    }
    suite.bench(
        "logic/kleene_3vl/200",
        "200 iterations of 8 Kleene 3VL checks",
        || eval_fn_ok(&interp, "kleene_matrix", int_v(200)),
    );

    let expected_coal: i64 = (0..500_i64).map(|i| if i % 3 == 0 { 7 } else { i }).sum();
    if suite.enabled("logic/coalesce/500") {
        assert_eq!(
            eval_fn_ok(&interp, "coalesce_loop", int_v(500)),
            int_v(expected_coal)
        );
    }
    suite.bench(
        "logic/coalesce/500",
        "500 chained ?? coalesce evaluations",
        || eval_fn_ok(&interp, "coalesce_loop", int_v(500)),
    );

    for n in [10_i64, 100, 1_000] {
        let name = format!("logic/in_list/{n}");
        let arg = Value::Tuple(vec![int_v(-1), int_list(n, 0)]);
        if suite.enabled(&name) {
            assert_eq!(eval_fn_ok(&interp, "in_list", arg.clone()), bool_v(false));
        }
        let mut ctx = (&interp, arg);
        suite.bench_with(
            &name,
            &format!("miss scanning {n}-element int list"),
            &mut ctx,
            |(_, arg)| arg.clone(),
            |(interp, _), input| eval_fn_ok(interp, "in_list", input),
            |_, _| {},
        );
    }

    let name = "logic/in_list_unknown/100";
    let mut items: Vec<Value<MockScalar>> = (0..100_i64).map(int_v).collect();
    items[50] = Value::Unknown;
    let arg = Value::Tuple(vec![int_v(-1), Value::List(items)]);
    if suite.enabled(name) {
        assert_eq!(
            eval_fn_ok(&interp, "in_list_maybe", arg.clone()),
            Value::Unknown
        );
    }
    let mut ctx = (&interp, arg);
    suite.bench_with(
        name,
        "miss returning unknown on 100-element list containing unknown",
        &mut ctx,
        |(_, arg)| arg.clone(),
        |(interp, _), input| eval_fn_ok(interp, "in_list_maybe", input),
        |_, _| {},
    );
}

fn bench_pointers(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
struct Node {
    val: int,
    next: Maybe<*Node>,
}

struct Inner {
    a: int,
    b: int,
}

struct Outer {
    inner: Inner,
    count: int,
}

fn inc(p: *int) {
    *p = *p + 1;
}

fn linked_list_sum(n: int) -> int {
    var head: Maybe<*Node> = unknown;
    var i = 0;
    while i < n {
        head = &Node { val: i, next: head };
        i = i + 1;
    }
    var acc = 0;
    var cur = head;
    while true {
        if let node = cur {
            acc = acc + node.val;
            cur = node.next;
        } else {
            break;
        }
    }
    acc
}

fn alias_mutation(n: int) -> int {
    var x = 0;
    let p1 = &x;
    let p2 = &x;
    var i = 0;
    var eq_hits = 0;
    while i < n {
        inc(p1);
        *p2 = *p2 + 2;
        if p1 == p2 {
            eq_hits = eq_hits + 1;
        }
        i = i + 1;
    }
    x + eq_hits
}

fn interior_field(n: int) -> int {
    var o = Outer { inner: Inner { a: 0, b: 1 }, count: 0 };
    let pa = &o.inner.a;
    let pi = &o.inner;
    var i = 0;
    while i < n {
        *pa = *pa + i;
        pi.b = pi.b + 1;
        o.count = o.count + 1;
        i = i + 1;
    }
    o.inner.a + o.inner.b + o.count
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("ptr/linked_list/200") {
        assert_eq!(
            eval_fn_ok(&interp, "linked_list_sum", int_v(200)),
            int_v(19_900)
        );
    }
    suite.bench(
        "ptr/linked_list/200",
        "allocate and traverse 200 arena-linked nodes",
        || eval_fn_ok(&interp, "linked_list_sum", int_v(200)),
    );

    if suite.enabled("ptr/alias_mutation/500") {
        assert_eq!(
            eval_fn_ok(&interp, "alias_mutation", int_v(500)),
            int_v(2_000)
        );
    }
    suite.bench(
        "ptr/alias_mutation/500",
        "500 aliased *int updates and pointer equality checks",
        || eval_fn_ok(&interp, "alias_mutation", int_v(500)),
    );

    let expected_interior: i64 = (0..500_i64).sum::<i64>() + 501 + 500;
    if suite.enabled("ptr/interior_field/500") {
        assert_eq!(
            eval_fn_ok(&interp, "interior_field", int_v(500)),
            int_v(expected_interior)
        );
    }
    suite.bench(
        "ptr/interior_field/500",
        "500 nested interior field pointer updates",
        || eval_fn_ok(&interp, "interior_field", int_v(500)),
    );
}

fn bench_callbacks(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
import schema::users;

query shallow(min_score: int, tier: string, ids: List<int>) {
    let is_active = \u -> u.active;
    let meets_score = \u -> u.score >= min_score;
    let matches_tier = \u -> u.tier == tier;
    let eligible = \u -> is_active(u) && meets_score(u) && matches_tier(u);
    users
        .filter(\u -> eligible(u) && u.id in ids)
        .map(\u -> { id: u.id, name: u.name, score: u.score })
}

query record_project_inline(bonus: int) {
    let compute_rank = \r -> r.net * 2 + r.score - r.penalty;
    let label = \r -> r.handle;
    users.map(\u -> {
        id: u.id,
        handle: label(u { name => handle }),
        rank_val: compute_rank(u { net: u.score + bonus, penalty: 5, name => handle }),
    })
}

query or_chain(names: List<string>) {
    var pred = \u -> false;
    for name in names {
        let prev = pred;
        pred = \u -> prev(u) || u.name == name;
    }
    users
        .filter(\u -> pred(u))
        .map(\u -> { id: u.id, name: u.name })
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("callback/shallow") {
        let out = eval_query_ok(
            &interp,
            "shallow",
            vec![int_v(50), str_v("gold"), int_list(5, 1)],
        );
        assert_graph_pure(&out.graph);
        assert_eq!(out.params.len(), 3);
        assert_eq!(out.graph.nodes.len(), 3);
    }
    suite.bench(
        "callback/shallow",
        "4 composed query callbacks with scalar and list captures",
        || {
            eval_query_ok(
                &interp,
                "shallow",
                vec![int_v(50), str_v("gold"), int_list(5, 1)],
            )
        },
    );

    if suite.enabled("callback/record_project_inline") {
        let out = eval_query_ok(&interp, "record_project_inline", vec![int_v(10)]);
        assert_graph_pure(&out.graph);
        assert_eq!(out.params, vec![ParamValue::Scalar(MockScalar::Int(10))]);
        let root = &out.graph.nodes[out.graph.root.0 as usize];
        match &root.kind {
            RelNodeKind::Map { proj, .. } => assert!(count_scalar_nodes(proj) >= 8),
            other => panic!("expected Map root, got {other:?}"),
        }
    }
    suite.bench(
        "callback/record_project_inline",
        "inline callbacks projecting through record updates and renames",
        || eval_query_ok(&interp, "record_project_inline", vec![int_v(10)]),
    );

    for n in [10_usize, 50, 100] {
        let name = format!("callback/or_chain/{n}");
        let names = Value::List((0..n).map(|i| str_v(&format!("user_{i}"))).collect());
        if suite.enabled(&name) {
            let out = eval_query_ok(&interp, "or_chain", vec![names.clone()]);
            assert_graph_pure(&out.graph);
            assert_eq!(out.params.len(), n);
            let filter_node = out
                .graph
                .nodes
                .iter()
                .find(|node| matches!(node.kind, RelNodeKind::Filter { .. }))
                .expect("Filter node");
            let RelNodeKind::Filter { pred, .. } = &filter_node.kind else {
                unreachable!()
            };
            assert_eq!(count_scalar_nodes(pred), 4 * n + 1);
        }
        let mut ctx = (&interp, names);
        suite.bench_with(
            &name,
            &format!("{n}-clause dynamic OR callback chain"),
            &mut ctx,
            |(_, names)| vec![names.clone()],
            |(interp, _), args| eval_query_ok(interp, "or_chain", args),
            |_, _| {},
        );
    }
}

fn bench_relgraph(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
import schema::users;
import schema::orders;
import schema::bans;

query simple_filter_map(min_amount: int) {
    orders
        .filter(\o -> o.status == "paid" && o.amount >= min_amount)
        .map(\o -> { id: o.id, user_id: o.user_id, net: o.amount - o.discount })
        .sort(:net desc, :id asc)
        .limit(50)
}

query chained_pipeline(min_score: int, status: string, page_size: int, page_offset: int) {
    users
        .filter(\u -> u.active && u.score >= min_score)
        .inner_join(
            orders.filter(\o -> o.status == status),
            \(u, o) -> u.id == o.user_id,
            \(u, o) -> {
                order_id: o.id,
                user_id: u.id,
                name: u.name,
                tier: u.tier,
                net: o.amount - o.discount,
            },
        )
        .left_join(
            bans,
            \(r, b) -> r.user_id == b.user_id,
            \(r, b) -> {
                order_id: r.order_id,
                user_id: r.user_id,
                name: r.name,
                tier: r.tier,
                net: r.net,
                banned: !is_unknown(b.reason),
            },
        )
        .filter(\r -> !r.banned)
        .window(
            partition(:tier),
            sort(:net desc, :order_id asc),
            \r -> r {
                rank_in_tier: row_number(),
                prev_net: lag(r.net, 1),
            },
        )
        .window(
            partition(:tier),
            sort(:net desc, :order_id asc),
            rows(..=@),
            \r -> {
                order_id: r.order_id,
                name: r.name,
                tier: r.tier,
                net: r.net,
                rank_in_tier: r.rank_in_tier,
                prev_net: r.prev_net,
                running_net: sum(r.net),
            },
        )
        .sort(:tier asc, :rank_in_tier asc)
        .limit(page_size)
        .offset(page_offset)
}

query dag_union_group(min_amount: int) {
    let eligible = users
        .filter(\u -> u.active)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amount),
            \(u, o) -> u.id == o.user_id,
        )
        .exclude_join(bans, \(u, b) -> u.id == b.user_id);
    eligible
        .union_all(eligible)
        .inner_join(
            orders,
            \(u, o) -> u.id == o.user_id,
            \(u, o) -> { tier: u.tier, amount: o.amount },
        )
        .group_by(:tier, \r -> {
            tier: r.tier,
            order_count: count(),
            total_amount: sum(r.amount),
            avg_amount: avg(r.amount),
        })
        .distinct()
        .sort(:tier asc)
}

query dynamic_filters(thresholds: List<int>) {
    var q = orders;
    for t in thresholds {
        q = q.filter(\o -> o.amount >= t);
    }
    q.map(\o -> { id: o.id, amount: o.amount }).sort(:id asc).limit(100)
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("relgraph/simple_filter_map") {
        let out = eval_query_ok(&interp, "simple_filter_map", vec![int_v(5_000)]);
        assert_graph_pure(&out.graph);
        assert_eq!(out.graph.nodes.len(), 5);
        assert_eq!(out.params.len(), 1);
    }
    suite.bench(
        "relgraph/simple_filter_map",
        "scan -> filter -> map -> sort -> limit",
        || eval_query_ok(&interp, "simple_filter_map", vec![int_v(5_000)]),
    );

    if suite.enabled("relgraph/chained_pipeline") {
        let out = eval_query_ok(
            &interp,
            "chained_pipeline",
            vec![int_v(10), str_v("paid"), int_v(25), int_v(50)],
        );
        assert_graph_pure(&out.graph);
        assert!(out.graph.nodes.len() >= 12);
        assert_eq!(out.params.len(), 2);
    }
    suite.bench(
        "relgraph/chained_pipeline",
        "filter, inner/left join, 2 windows, sort, limit, offset",
        || {
            eval_query_ok(
                &interp,
                "chained_pipeline",
                vec![int_v(10), str_v("paid"), int_v(25), int_v(50)],
            )
        },
    );

    if suite.enabled("relgraph/dag_union_group") {
        let out = eval_query_ok(&interp, "dag_union_group", vec![int_v(100)]);
        assert_graph_pure(&out.graph);
        assert!(out.graph.nodes.len() >= 11);
        assert_eq!(out.params.len(), 1);
    }
    suite.bench(
        "relgraph/dag_union_group",
        "shared DAG union_all, filter/exclude join, group_by, distinct",
        || eval_query_ok(&interp, "dag_union_group", vec![int_v(100)]),
    );

    let thresholds = int_list(20, 10);
    if suite.enabled("relgraph/dynamic_filters/20") {
        let out = eval_query_ok(&interp, "dynamic_filters", vec![thresholds.clone()]);
        assert_graph_pure(&out.graph);
        assert_eq!(out.graph.nodes.len(), 24);
        assert_eq!(out.params.len(), 20);
    }
    let mut ctx = (&interp, thresholds);
    suite.bench_with(
        "relgraph/dynamic_filters/20",
        "20 chained filter nodes built in a loop",
        &mut ctx,
        |(_, thresholds)| vec![thresholds.clone()],
        |(interp, _), args| eval_query_ok(interp, "dynamic_filters", args),
        |_, _| {},
    );
}

fn bench_query_value(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
import schema::users;
import schema::orders;

struct FlatOverview {
    z_orders: rel { id: int, amount: int },
    m_featured: First<{ id: int, name: string }>,
    a_primary: One<{ id: int, email: string }>,
    label: string,
}

enum Section {
    Empty,
    Single(First<{ id: int, amount: int }>),
    Detail {
        z_rows: rel { id: int, status: string },
        a_owner: One<{ id: int, name: string }>,
    },
}

struct Dashboard {
    title: string,
    pair: (First<{ id: int }>, rel { id: int, amount: int }),
    sections: List<Section>,
    trailing: One<{ id: int }>,
}

query flat_struct(user_id: int) -> FlatOverview {
    FlatOverview {
        label: "overview",
        a_primary: users.filter(\u -> u.id == user_id).map(\u -> { id: u.id, email: u.email }).one(),
        m_featured: users.filter(\u -> u.active).sort(:score desc).map(\u -> { id: u.id, name: u.name }).first(),
        z_orders: orders.filter(\o -> o.user_id == user_id).map(\o -> { id: o.id, amount: o.amount }),
    }
}

query nested_composite(user_id: int) -> Dashboard {
    let base_orders = orders.filter(\o -> o.user_id == user_id);
    let base_user = users.filter(\u -> u.id == user_id);
    Dashboard {
        trailing: base_user.map(\u -> { id: u.id }).one(),
        sections: [
            Section::Detail {
                a_owner: base_user.map(\u -> { id: u.id, name: u.name }).one(),
                z_rows: base_orders.filter(\o -> o.status == "open").map(\o -> { id: o.id, status: o.status }),
            },
            Section::Single(base_orders.sort(:amount desc).map(\o -> { id: o.id, amount: o.amount }).first()),
            Section::Empty,
            Section::Detail {
                a_owner: base_user.map(\u -> { id: u.id, name: u.name }).one(),
                z_rows: base_orders.filter(\o -> o.status == "paid").map(\o -> { id: o.id, status: o.status }),
            },
        ],
        pair: (
            base_user.map(\u -> { id: u.id }).first(),
            base_orders.map(\o -> { id: o.id, amount: o.amount }).limit(10),
        ),
        title: "dashboard",
    }
}

query many_slots(n: int) -> List<First<{ id: int, name: string }>> {
    let base = users.filter(\u -> u.active).map(\u -> { id: u.id, name: u.name });
    var out = ([] : List<First<{ id: int, name: string }>>);
    var i = 0;
    while i < n {
        let q = base.filter(\u -> u.id == i).first();
        out = append(out, q);
        i = i + 1;
    }
    out
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    if suite.enabled("query_value/flat_struct") {
        let out = eval_query_value_ok(&interp, "flat_struct", vec![int_v(42)]);
        assert_eq!(out.queries.len(), 3);
        assert_eq!(out.queries[0].cardinality, RowCardinality::Many);
        assert_eq!(out.queries[1].cardinality, RowCardinality::Optional);
        assert_eq!(out.queries[2].cardinality, RowCardinality::One);
        match &out.template {
            ResultTemplate::Struct { fields, .. } => {
                assert_eq!(fields[0], ("z_orders".to_string(), ResultTemplate::Query(0)));
                assert_eq!(fields[1], ("m_featured".to_string(), ResultTemplate::Query(1)));
                assert_eq!(fields[2], ("a_primary".to_string(), ResultTemplate::Query(2)));
            }
            other => panic!("expected Struct template, got {other:?}"),
        }
    }
    suite.bench(
        "query_value/flat_struct",
        "struct with 3 reordered query slots (rel, First, One)",
        || eval_query_value_ok(&interp, "flat_struct", vec![int_v(42)]),
    );

    if suite.enabled("query_value/nested_composite") {
        let out = eval_query_value_ok(&interp, "nested_composite", vec![int_v(42)]);
        assert_eq!(out.queries.len(), 8);
        match &out.template {
            ResultTemplate::Struct { fields, .. } => match &fields[2].1 {
                ResultTemplate::List(items) => {
                    assert_eq!(items.len(), 4);
                    assert!(matches!(
                        &items[0],
                        ResultTemplate::Enum {
                            variant,
                            payload: EnumTemplatePayload::Struct(_),
                            ..
                        } if variant == "Detail"
                    ));
                }
                other => panic!("expected List of sections, got {other:?}"),
            },
            other => panic!("expected Struct template, got {other:?}"),
        }
    }
    suite.bench(
        "query_value/nested_composite",
        "nested struct, tuple, list, and enums with 8 query slots",
        || eval_query_value_ok(&interp, "nested_composite", vec![int_v(42)]),
    );

    if suite.enabled("query_value/many_slots/64") {
        let out = eval_query_value_ok(&interp, "many_slots", vec![int_v(64)]);
        assert_eq!(out.queries.len(), 64);
        assert_eq!(out.params.len(), 64);
    }
    suite.bench(
        "query_value/many_slots/64",
        "list of 64 embedded First<R> query slots",
        || eval_query_value_ok(&interp, "many_slots", vec![int_v(64)]),
    );
}

fn bench_modplan(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
import schema::users;
import schema::orders;
import schema::order_updates;
import schema::bans;

struct NewOrder {
    id: int,
    user_id: int,
    status: string,
    amount: int,
    discount: int,
    note: Maybe<string>,
}

type UserRow = {
    id: int,
    name: string,
    email: string,
    region: Maybe<string>,
    tier: string,
    active: bool,
    score: int,
    age: Maybe<int>,
};

struct UserPatch {
    name: Maybe<string>,
    email: Maybe<string>,
    region: Maybe<string>,
    tier: Maybe<string>,
    active: Maybe<bool>,
    score: Maybe<int>,
}

modify insert_one(row: NewOrder) {
    orders
        .insert({
            id: row.id,
            user_id: row.user_id,
            status: row.status,
            amount: row.amount,
            discount: row.discount,
            note: row.note,
        })
        .on_conflict(:id, \(existing, excluded) -> existing {
            status: excluded.status,
            amount: excluded.amount,
        })
        .returning(\o -> { id: o.id, status: o.status })
}

modify bulk_insert(rows: List<NewOrder>) {
    orders.insert(rows).on_conflict(:id)
}

modify dynamic_update(user_id: int, patch: UserPatch) {
    var updater: \UserRow -> UserRow = \u -> u;
    if let name = patch.name {
        let prev = updater;
        updater = \u -> prev(u) { name: name };
    }
    if let email = patch.email {
        let prev = updater;
        updater = \u -> prev(u) { email: email };
    }
    if let region = patch.region {
        let next_region: Maybe<string> = region;
        let prev = updater;
        updater = \u -> prev(u) { region: next_region };
    }
    if let tier = patch.tier {
        let prev = updater;
        updater = \u -> prev(u) { tier: tier };
    }
    if let active = patch.active {
        let prev = updater;
        updater = \u -> prev(u) { active: active };
    }
    if let score = patch.score {
        let prev = updater;
        updater = \u -> prev(u) { score: score };
    }
    users
        .filter(\u -> u.id == user_id)
        .update(updater)
        .returning(\u -> { id: u.id, tier: u.tier, score: u.score })
}

modify update_filter_join(cur_tier: string, new_tier: string, min_amount: int) {
    users
        .filter(\u -> u.tier == cur_tier && u.active)
        .filter_join(
            orders.filter(\o -> o.status == "paid" && o.amount >= min_amount),
            \(u, o) -> u.id == o.user_id,
        )
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
        .update(\u -> u { tier: new_tier, score: u.score + 10 })
        .returning(\u -> { id: u.id, tier: u.tier })
}

modify update_from_join(target_status: string, min_new_amount: int) {
    orders
        .filter(\o -> o.status == target_status)
        .update_from_join(
            order_updates.filter(\s -> s.new_amount >= min_new_amount),
            \(o, s) -> o.id == s.order_id,
            \(o, s) -> o { status: s.new_status, amount: s.new_amount },
        )
        .returning(\o -> { id: o.id, status: o.status, amount: o.amount })
}

modify delete_filter_join(min_amount: int) {
    orders
        .filter(\o -> o.status == "cancelled")
        .filter_join(
            bans,
            \(o, b) -> o.user_id == b.user_id,
        )
        .filter(\o -> o.amount < min_amount)
        .delete()
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    let new_order_id = module
        .structs
        .iter()
        .find(|s| s.name == "NewOrder")
        .expect("NewOrder struct")
        .id;
    let make_order = |i: i64| Value::Struct {
        struct_id: new_order_id,
        fields: BTreeMap::from([
            ("id".to_string(), int_v(i)),
            ("user_id".to_string(), int_v((i * 31) % 1_000 + 1)),
            ("status".to_string(), str_v("open")),
            ("amount".to_string(), int_v((i * 7919) % 10_007)),
            ("discount".to_string(), int_v(i % 25)),
            (
                "note".to_string(),
                if i % 4 == 0 {
                    Value::Unknown
                } else {
                    str_v("batch")
                },
            ),
        ]),
    };

    if suite.enabled("modplan/insert_values") {
        let out = eval_modify_ok(&interp, "insert_one", vec![make_order(1)]);
        assert_eq!(out.params.len(), 6);
        assert!(out.plan.returning.is_some());
        assert!(matches!(
            out.plan.kind,
            ModPlanKind::InsertValues {
                on_conflict: Some(_),
                ..
            }
        ));
    }
    suite.bench(
        "modplan/insert_values",
        "single-row insert with on_conflict do_update and returning",
        || eval_modify_ok(&interp, "insert_one", vec![make_order(1)]),
    );

    for n in [10_i64, 100, 1_000] {
        let name = format!("modplan/bulk_insert/{n}");
        let rows = Value::List((1..=n).map(make_order).collect());
        if suite.enabled(&name) {
            let out = eval_modify_ok(&interp, "bulk_insert", vec![rows.clone()]);
            assert_eq!(out.params.len(), (n * 6) as usize);
            match &out.plan.kind {
                ModPlanKind::InsertMany {
                    columns,
                    rows: plan_rows,
                    on_conflict,
                } => {
                    assert_eq!(columns.len(), 6);
                    assert_eq!(plan_rows.len(), n as usize);
                    assert!(on_conflict.is_some());
                }
                other => panic!("expected InsertMany, got {other:?}"),
            }
        }
        let mut ctx = (&interp, rows);
        suite.bench_with(
            &name,
            &format!("bulk insert of {n} 6-column structs with on_conflict"),
            &mut ctx,
            |(_, rows)| vec![rows.clone()],
            |(interp, _), args| eval_modify_ok(interp, "bulk_insert", args),
            |_, _| {},
        );
    }

    let patch_id = module
        .structs
        .iter()
        .find(|s| s.name == "UserPatch")
        .expect("UserPatch struct")
        .id;
    let patch = Value::Struct {
        struct_id: patch_id,
        fields: BTreeMap::from([
            ("name".to_string(), str_v("Ada")),
            ("email".to_string(), str_v("ada@example.com")),
            ("region".to_string(), Value::Unknown),
            ("tier".to_string(), str_v("platinum")),
            ("active".to_string(), bool_v(true)),
            ("score".to_string(), int_v(999)),
        ]),
    };
    if suite.enabled("modplan/dynamic_update") {
        let out = eval_modify_ok(&interp, "dynamic_update", vec![int_v(7), patch.clone()]);
        assert_eq!(out.params.len(), 6);
        match &out.plan.kind {
            ModPlanKind::Update { assignments, .. } => assert_eq!(assignments.len(), 5),
            other => panic!("expected Update, got {other:?}"),
        }
    }
    let mut patch_ctx = (&interp, patch);
    suite.bench_with(
        "modplan/dynamic_update",
        "chained updater callback across 6 optional fields (5 set)",
        &mut patch_ctx,
        |(_, patch)| vec![int_v(7), patch.clone()],
        |(interp, _), args| eval_modify_ok(interp, "dynamic_update", args),
        |_, _| {},
    );

    if suite.enabled("modplan/update_filter_join") {
        let out = eval_modify_ok(
            &interp,
            "update_filter_join",
            vec![str_v("silver"), str_v("gold"), int_v(500)],
        );
        assert_eq!(out.params.len(), 3);
        match &out.plan.kind {
            ModPlanKind::Update {
                predicates,
                exists_filters,
                assignments,
                ..
            } => {
                assert_eq!(predicates.len(), 1);
                assert_eq!(exists_filters.len(), 2);
                assert_eq!(assignments.len(), 2);
            }
            other => panic!("expected Update, got {other:?}"),
        }
    }
    suite.bench(
        "modplan/update_filter_join",
        "update with filter_join, exclude_join, and returning",
        || {
            eval_modify_ok(
                &interp,
                "update_filter_join",
                vec![str_v("silver"), str_v("gold"), int_v(500)],
            )
        },
    );

    if suite.enabled("modplan/update_from_join") {
        let out = eval_modify_ok(
            &interp,
            "update_from_join",
            vec![str_v("open"), int_v(100)],
        );
        assert_eq!(out.params.len(), 2);
        match &out.plan.kind {
            ModPlanKind::Update {
                from: Some(_),
                assignments,
                ..
            } => assert_eq!(assignments.len(), 2),
            other => panic!("expected Update with from clause, got {other:?}"),
        }
    }
    suite.bench(
        "modplan/update_from_join",
        "update_from_join with filtered target and source plus returning",
        || {
            eval_modify_ok(
                &interp,
                "update_from_join",
                vec![str_v("open"), int_v(100)],
            )
        },
    );

    if suite.enabled("modplan/delete_filter_join") {
        let out = eval_modify_ok(&interp, "delete_filter_join", vec![int_v(250)]);
        assert_eq!(out.params.len(), 1);
        match &out.plan.kind {
            ModPlanKind::Delete {
                predicates,
                exists_filters,
            } => {
                assert_eq!(predicates.len(), 2);
                assert_eq!(exists_filters.len(), 1);
            }
            other => panic!("expected Delete, got {other:?}"),
        }
    }
    suite.bench(
        "modplan/delete_filter_join",
        "delete with interleaved filters and filter_join",
        || eval_modify_ok(&interp, "delete_filter_join", vec![int_v(250)]),
    );
}

fn bench_casts(suite: &mut harness::Suite, catalog: &Catalog) {
    let module = compile_mod(
        r#"
fn cast_numeric(n: int) -> int {
    var i = 0;
    var acc = 0;
    while i < n {
        let f = cast(i, float64);
        let back = cast(f, int);
        let wide = cast(back, int64);
        let narrow = cast(wide, int);
        acc = acc + narrow;
        i = i + 1;
    }
    acc
}

fn cast_string_and_opaque(n: int, raw_num: string, raw_flag: string, raw_uuid: string) -> int {
    var i = 0;
    var acc = 0;
    while i < n {
        let s = cast(i, string);
        let _ = cast(s, int);
        let parsed = cast(raw_num, int);
        let flag = cast(raw_flag, bool);
        let id = cast(raw_uuid, uuid);
        let _ = cast(id, string);
        acc = acc + parsed + (if flag { 1 } else { 0 });
        i = i + 1;
    }
    acc
}

fn cast_unknown(n: int) -> int {
    let missing: Maybe<int> = unknown;
    var i = 0;
    var acc = 0;
    while i < n {
        let a = cast(missing, string);
        let b = cast(missing, float64);
        let c = cast(missing, int64);
        if is_unknown(a) && is_unknown(b) && is_unknown(c) {
            acc = acc + 1;
        }
        i = i + 1;
    }
    acc
}
"#,
        catalog,
    );
    let interp = Interpreter::new(&module, &MockRuntime);

    let expected_num: i64 = (0..500_i64).sum();
    if suite.enabled("cast/numeric/500") {
        assert_eq!(
            eval_fn_ok(&interp, "cast_numeric", int_v(500)),
            int_v(expected_num)
        );
    }
    suite.bench(
        "cast/numeric/500",
        "2000 int/float64/int64 eval_cast calls",
        || eval_fn_ok(&interp, "cast_numeric", int_v(500)),
    );

    let str_arg = Value::Tuple(vec![
        int_v(200),
        str_v("42"),
        str_v("true"),
        str_v("550e8400-e29b-41d4-a716-446655440000"),
    ]);
    if suite.enabled("cast/string_and_opaque/200") {
        assert_eq!(
            eval_fn_ok(&interp, "cast_string_and_opaque", str_arg.clone()),
            int_v(200 * 43)
        );
    }
    let mut ctx = (&interp, str_arg);
    suite.bench_with(
        "cast/string_and_opaque/200",
        "1200 string parse/format and opaque uuid eval_cast calls",
        &mut ctx,
        |(_, arg)| arg.clone(),
        |(interp, _), input| eval_fn_ok(interp, "cast_string_and_opaque", input),
        |_, _| {},
    );

    if suite.enabled("cast/unknown/500") {
        assert_eq!(eval_fn_ok(&interp, "cast_unknown", int_v(500)), int_v(500));
    }
    suite.bench(
        "cast/unknown/500",
        "1500 Maybe unknown eval_cast passthroughs",
        || eval_fn_ok(&interp, "cast_unknown", int_v(500)),
    );
}

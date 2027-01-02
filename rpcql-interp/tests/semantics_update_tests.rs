use rpcql_compiler::{compile, compile_for_tests, NoopModuleLoader};
use rpcql_core::{
    Catalog, CompiledModule, MockDialect, ModPlanKind, ParamValue, RowCardinality, TableSchema,
    Type,
};
use rpcql_interp::{
    Budgets, EvalModOutput, Interpreter, MockRuntime, MockScalar, RuntimeError, TestDbHost, Value,
};
use std::collections::{BTreeMap, BTreeSet};

fn test_catalog() -> Catalog {
    let mut cat = Catalog::new();
    cat.add_table(TableSchema::new(
        "users",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "orders",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("amount".to_string(), Type::int()),
            ("note".to_string(), Type::maybe(Type::scalar("string"))),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "single",
        BTreeMap::from([("id".to_string(), Type::int())]),
    ));
    let mut accounts = TableSchema::new(
        "accounts",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("email".to_string(), Type::scalar("string")),
            ("nickname".to_string(), Type::maybe(Type::scalar("string"))),
            ("role".to_string(), Type::scalar("string")),
        ]),
    );
    accounts.defaults = BTreeSet::from(["role".to_string()]);
    cat.add_table(accounts);
    cat
}

fn compile_mod(src: &str) -> CompiledModule {
    compile(src, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| {
            panic!(
                "compile failed:\n{}",
                e.iter().map(|d| d.format(src)).collect::<Vec<_>>().join("\n")
            )
        })
        .module
}

fn eval_fn_unit(src: &str, name: &str) -> Value<MockScalar> {
    let m = compile_mod(src);
    Interpreter::new(&m, &MockRuntime)
        .eval_fn(name, Value::Unit)
        .unwrap_or_else(|e| panic!("eval_fn `{name}` failed: {e}"))
}

fn run_modify(src: &str, name: &str, args: Vec<Value<MockScalar>>) -> EvalModOutput<MockScalar> {
    let m = compile_mod(src);
    Interpreter::new(&m, &MockRuntime)
        .eval_modify(name, args)
        .unwrap_or_else(|e| panic!("eval_modify `{name}` failed: {e}"))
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

struct StubHost {
    seeded: Vec<(String, Vec<Vec<(String, Value<MockScalar>)>>)>,
}

impl TestDbHost<MockScalar> for StubHost {
    fn exec_query(
        &mut self,
        _module: &CompiledModule,
        query_name: &str,
        _args: Vec<Value<MockScalar>>,
    ) -> Result<Value<MockScalar>, String> {
        match query_name {
            "get_one_single" => Ok(Value::Record(BTreeMap::from([("id".to_string(), int_v(7))]))),
            "get_one_order" => Ok(Value::Record(BTreeMap::from([
                ("id".to_string(), int_v(1)),
                ("amount".to_string(), int_v(50)),
                ("note".to_string(), Value::Unknown),
            ]))),
            other => Err(format!("unexpected query {other}")),
        }
    }

    fn exec_modify(
        &mut self,
        _module: &CompiledModule,
        _mod_name: &str,
        _args: Vec<Value<MockScalar>>,
    ) -> Result<Value<MockScalar>, String> {
        Ok(int_v(1))
    }

    fn seed_rows(
        &mut self,
        table: &str,
        rows: Vec<Vec<(String, Value<MockScalar>)>>,
    ) -> Result<(), String> {
        self.seeded.push((table.to_string(), rows));
        Ok(())
    }
}

// ============================================================================
// Decision #3: Structural `==` / `!=` runtime semantics
// ============================================================================

#[test]
fn structural_eq_unit_tuples_lists_structs_enums_ptrs() {
    let src = r#"
struct S { x: int, y: Maybe<int> }
struct Box<T> { v: T }
enum Opt<T> { None, Some(T) }
enum E {
    Unit,
    Tup(int, string),
    Rec { a: int, b: Maybe<int> },
}

fn check_unit() -> (bool, bool) { (() == (), () != ()) }

fn check_tuples() -> List<bool> {
    let u1: Maybe<int> = unknown;
    let u2: Maybe<int> = unknown;
    let one: Maybe<int> = 1;
    [
        (1, "a") == (1, "a"),
        (1, "a") == (1, "b"),
        ((1, 2), (3, 4)) == ((1, 2), (3, 4)),
        ((1, 2), (3, 4)) != ((1, 2), (3, 5)),
        (u1, 1) == (u2, 1),
        (u1, 1) == (one, 1),
        (u1, 1) != (u2, 1),
    ]
}

fn check_lists() -> List<bool> {
    let empty: List<int> = [];
    let u1: Maybe<int> = unknown;
    let u2: Maybe<int> = unknown;
    let one: Maybe<int> = 1;
    [
        empty == [],
        [1, 2] == [1, 2],
        [1, 2] == [1, 2, 3],
        [1, 2] == [1, 3],
        [1, 2] != [1, 3],
        [u1] == [u2],
        [u1] == [one],
        [] == [1],
        [[1, 2], [3]] == [[1, 2], [3]],
        [[1, 2], [3]] == [[1, 2], [4]],
    ]
}

fn check_structs() -> List<bool> {
    let a = S { x: 1, y: unknown };
    let b = S { y: unknown, x: 1 };
    let c = S { x: 1, y: 1 };
    let d = S { x: 2, y: unknown };
    [
        a == b,
        a != b,
        a == c,
        a != c,
        a == d,
        Box { v: 5 } == Box { v: 5 },
        Box { v: 5 } != Box { v: 6 },
    ]
}

fn check_enums() -> List<bool> {
    let u: Maybe<int> = unknown;
    [
        E::Unit == E::Unit,
        E::Unit != E::Unit,
        E::Unit == E::Tup(1, "a"),
        E::Tup(1, "a") == E::Tup(1, "a"),
        E::Tup(1, "a") == E::Tup(1, "b"),
        E::Tup(1, "a") != E::Tup(2, "a"),
        E::Rec { a: 1, b: u } == E::Rec { b: unknown, a: 1 },
        E::Rec { a: 1, b: u } == E::Rec { a: 1, b: 2 },
        Opt::Some(3) == Opt::Some(3),
        Opt::Some(3) == Opt::Some(4),
        Opt::Some(3) == Opt::None,
        (Opt::None : Opt<int>) == Opt::None,
    ]
}

fn check_ptrs() -> List<bool> {
    var a = 1;
    var b = 1;
    let pa1 = &a;
    let pa2 = &a;
    let pb = &b;
    [
        pa1 == pa2,
        pa1 == pb,
        pa1 != pb,
        (pa1, 1) == (pa2, 1),
        (pa1, 1) == (pb, 1),
        [pa1] == [pa2],
        [pa1] == [pb],
        Box { v: pa1 } == Box { v: pa2 },
        Box { v: pa1 } == Box { v: pb },
    ]
}

fn check_deferred() -> (bool, Maybe<bool>) {
    let x = [];
    let m = unknown;
    (x == [1], m == S { x: 1, y: unknown })
}
"#;
    assert_eq!(
        eval_fn_unit(src, "check_unit"),
        Value::Tuple(vec![bool_v(true), bool_v(false)])
    );
    assert_eq!(
        eval_fn_unit(src, "check_tuples"),
        Value::List(vec![
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(true),
            bool_v(true),
            bool_v(false),
            bool_v(false),
        ])
    );
    assert_eq!(
        eval_fn_unit(src, "check_lists"),
        Value::List(vec![
            bool_v(true),
            bool_v(true),
            bool_v(false),
            bool_v(false),
            bool_v(true),
            bool_v(true),
            bool_v(false),
            bool_v(false),
            bool_v(true),
            bool_v(false),
        ])
    );
    assert_eq!(
        eval_fn_unit(src, "check_structs"),
        Value::List(vec![
            bool_v(true),
            bool_v(false),
            bool_v(false),
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(true),
        ])
    );
    assert_eq!(
        eval_fn_unit(src, "check_enums"),
        Value::List(vec![
            bool_v(true),
            bool_v(false),
            bool_v(false),
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(false),
            bool_v(false),
            bool_v(true),
        ])
    );
    assert_eq!(
        eval_fn_unit(src, "check_ptrs"),
        Value::List(vec![
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(false),
            bool_v(true),
            bool_v(false),
        ])
    );
    assert_eq!(
        eval_fn_unit(src, "check_deferred"),
        Value::Tuple(vec![bool_v(false), Value::Unknown])
    );
}

#[test]
fn structural_eq_outer_maybe_lifting() {
    let src = r#"
struct S { x: int }

fn check() -> List<Maybe<bool>> {
    let s1 = S { x: 1 };
    let s2 = S { x: 2 };
    let ms1: Maybe<S> = s1;
    let ms1_copy: Maybe<S> = S { x: 1 };
    let ms2: Maybe<S> = s2;
    let u1: Maybe<S> = unknown;
    let u2: Maybe<S> = unknown;
    [
        u1 == s1,
        s1 == u1,
        u1 == u2,
        u1 != s1,
        ms1 == ms1_copy,
        ms1 != ms2,
        ms1 == s1,
        s2 == ms1,
    ]
}
"#;
    assert_eq!(
        eval_fn_unit(src, "check"),
        Value::List(vec![
            Value::Unknown,
            Value::Unknown,
            Value::Unknown,
            Value::Unknown,
            bool_v(true),
            bool_v(true),
            bool_v(true),
            bool_v(false),
        ])
    );
}

#[test]
fn structural_eq_deep_recursive_enum_does_not_stack_overflow() {
    let src = r#"
enum Chain { End(int), Step(Chain) }

fn build(depth: int, tail: int) -> Chain {
    var cur = Chain::End(tail);
    var i = 0;
    while i < depth {
        cur = Chain::Step(cur);
        i = i + 1;
    }
    cur
}

fn check_deep() -> (bool, bool) {
    let a = build(2000, 1);
    let b = build(2000, 1);
    let c = build(2000, 2);
    (a == b, a == c)
}
"#;
    let m = compile_mod(src);
    let budgets = Budgets {
        max_steps: 5_000_000,
        ..Budgets::default()
    };
    let out = Interpreter::new(&m, &MockRuntime)
        .with_budgets(budgets)
        .eval_fn("check_deep", Value::Unit)
        .expect("deep structural_eq should succeed without overflowing stack");
    assert_eq!(out, Value::Tuple(vec![bool_v(true), bool_v(false)]));
}

#[test]
fn structural_eq_record_and_shorthand_in_suite_test() {
    let src = r#"
import schema::single;
import schema::orders;

query get_one_single() { single.map(\r -> { id: r.id }).one() }
query get_one_order() { orders.map(\r -> { id: r.id, amount: r.amount, note: r.note }).one() }

suite s {
    test records() {
        let id = 7;
        let row = get_one_single();
        let exp7 = { id: 7 };
        let exp8 = { id: 8 };
        assert(row == exp7);
        assert(row == ({ id, }));
        assert(row != exp8);
        assert_eq(row, { id, });

        let id2 = 1;
        let amount = 50;
        let note: Maybe<string> = unknown;
        seed orders { { id: id2, amount } };
        let ord = get_one_order();
        assert_eq(ord, { id: id2, amount, note });
    }
}
"#;
    let plan = compile_for_tests(src, vec![], &NoopModuleLoader, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| panic!("compile_for_tests failed: {e:?}"));
    let test = &plan.suites[0].tests[0];
    let mut host = StubHost { seeded: vec![] };
    Interpreter::new(&plan.module, &MockRuntime)
        .eval_test(test, vec![], &mut host)
        .expect("eval_test should pass");
    assert_eq!(host.seeded.len(), 1);
    assert_eq!(host.seeded[0].0, "orders");
    assert_eq!(host.seeded[0].1.len(), 1);
}

// ============================================================================
// Decisions #5a & #5b: Single-row `returning` & `mod::noop` runtime
// ============================================================================

#[test]
fn eval_modify_sets_returning_cardinality_without_limit() {
    let src = r#"
import schema::orders;

modify ins_many() { orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }) }
modify ins_first() { orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).first() }
modify ins_one() { orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).one() }
modify upd_first() { orders.filter(\r -> r.id == 1).update(\r -> r { amount: 2 }).returning(\r -> { id: r.id }).first() }
modify upd_one() { orders.filter(\r -> r.id == 1).update(\r -> r { amount: 2 }).returning(\r -> { id: r.id }).one() }
modify del_first() { orders.filter(\r -> r.id == 1).delete().returning(\r -> { id: r.id }).first() }
modify del_one() { orders.filter(\r -> r.id == 1).delete().returning(\r -> { id: r.id }).one() }
modify upsert_first() { orders.insert({ id: 1, amount: 10 }).on_conflict(:id).returning(\r -> { id: r.id }).first() }
modify upsert_one() { orders.insert({ id: 1, amount: 10 }).on_conflict(:id, \(e, x) -> e { amount: x.amount }).returning(\r -> { id: r.id }).one() }
"#;
    for (name, expected_card, expected_kind) in [
        ("ins_many", RowCardinality::Many, "insert"),
        ("ins_first", RowCardinality::Optional, "insert"),
        ("ins_one", RowCardinality::One, "insert"),
        ("upd_first", RowCardinality::Optional, "update"),
        ("upd_one", RowCardinality::One, "update"),
        ("del_first", RowCardinality::Optional, "delete"),
        ("del_one", RowCardinality::One, "delete"),
        ("upsert_first", RowCardinality::Optional, "insert"),
        ("upsert_one", RowCardinality::One, "insert"),
    ] {
        let out = run_modify(src, name, vec![]);
        let actual_kind = match &out.plan.kind {
            ModPlanKind::InsertValues { .. } => "insert",
            ModPlanKind::Update { .. } => "update",
            ModPlanKind::Delete { .. } => "delete",
            other => panic!("unexpected plan kind for {name}: {other:?}"),
        };
        assert_eq!(actual_kind, expected_kind, "{name}");
        let ret = out
            .plan
            .returning
            .as_ref()
            .unwrap_or_else(|| panic!("{name} missing returning clause"));
        assert_eq!(ret.cardinality, expected_card, "{name}");
        assert_eq!(
            out.return_type.mod_return_row().map(|(c, _)| c),
            Some(expected_card),
            "{name} return_type"
        );
    }
}

#[test]
fn eval_modify_mod_noop_and_defense_in_depth_for_one() {
    let src = r#"
import schema::orders;

modify noop_int() -> mod int { mod::noop }
modify noop_rel() -> mod rel { id: int } { mod::noop }
modify noop_first() -> mod First<{ id: int }> { mod::noop }
modify maybe_ins(c: bool) -> mod First<{ id: int }> {
    (if c {
        orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id })
    } else {
        mod::noop
    }).first()
}
"#;
    for name in ["noop_int", "noop_rel", "noop_first"] {
        let out = run_modify(src, name, vec![]);
        assert_eq!(out.plan.kind, ModPlanKind::Noop, "{name}");
        assert!(out.plan.returning.is_none(), "{name}");
        assert!(out.params.is_empty(), "{name}");
    }

    let taken_noop = run_modify(src, "maybe_ins", vec![bool_v(false)]);
    assert_eq!(taken_noop.plan.kind, ModPlanKind::Noop);
    assert!(taken_noop.plan.returning.is_none());

    let taken_ins = run_modify(src, "maybe_ins", vec![bool_v(true)]);
    assert!(matches!(taken_ins.plan.kind, ModPlanKind::InsertValues { .. }));
    assert_eq!(
        taken_ins.plan.returning.as_ref().unwrap().cardinality,
        RowCardinality::Optional
    );

    let mut m = compile_mod("modify noop_one() -> mod First<{ id: int }> { mod::noop }");
    let row_ty = match m.modifications[0].return_type.mod_return_row() {
        Some((_, r)) => r.clone(),
        None => panic!("expected mod return row"),
    };
    m.modifications[0].return_type = Type::Mod(Box::new(Type::One(Box::new(row_ty))));
    let err = Interpreter::new(&m, &MockRuntime)
        .eval_modify("noop_one", vec![])
        .expect_err("defense-in-depth should reject mod::noop for mod One<S>");
    match err {
        RuntimeError::HostError(msg) => {
            assert!(msg.contains("mod::noop"), "unexpected message: {msg}");
            assert!(msg.contains("0 rows"), "unexpected message: {msg}");
            assert!(msg.contains("expected 1 row"), "unexpected message: {msg}");
        }
        other => panic!("expected HostError, got {other:?}"),
    }
}

#[test]
fn assert_err_catches_dynamic_mod_noop_one() {
    let src = r#"
import schema::orders;

fn make_ins_one(c: bool) -> mod One<{ id: int }> {
    (if c {
        orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id })
    } else {
        mod::noop
    }).one()
}

modify maybe_ins_one(c: bool) -> mod One<{ id: int }> {
    make_ins_one(c)
}

suite s {
    test noop_one_direct_and_modify() {
        assert_err(make_ins_one(false));
        assert_err(maybe_ins_one(false));
    }
}
"#;
    let plan = compile_for_tests(src, vec![], &NoopModuleLoader, &test_catalog(), &MockDialect)
        .unwrap_or_else(|e| panic!("compile_for_tests failed: {e:?}"));

    let err = Interpreter::new(&plan.module, &MockRuntime)
        .eval_modify("maybe_ins_one", vec![bool_v(false)])
        .expect_err("dynamic mod::noop with .one() must fail");
    match err {
        RuntimeError::HostError(msg) => {
            assert!(msg.contains("mod::noop"), "unexpected message: {msg}");
            assert!(msg.contains("0 rows"), "unexpected message: {msg}");
            assert!(msg.contains("expected 1 row"), "unexpected message: {msg}");
        }
        other => panic!("expected HostError, got {other:?}"),
    }

    struct EvalModifyHost;
    impl TestDbHost<MockScalar> for EvalModifyHost {
        fn exec_query(
            &mut self,
            _module: &CompiledModule,
            query_name: &str,
            _args: Vec<Value<MockScalar>>,
        ) -> Result<Value<MockScalar>, String> {
            Err(format!("unexpected query {query_name}"))
        }

        fn exec_modify(
            &mut self,
            module: &CompiledModule,
            mod_name: &str,
            args: Vec<Value<MockScalar>>,
        ) -> Result<Value<MockScalar>, String> {
            match Interpreter::new(module, &MockRuntime).eval_modify(mod_name, args) {
                Ok(_) => Ok(Value::Record(BTreeMap::from([("id".to_string(), int_v(1))]))),
                Err(RuntimeError::HostError(msg)) => Err(msg),
                Err(other) => panic!("expected HostError from eval_modify, got {other:?}"),
            }
        }

        fn seed_rows(
            &mut self,
            _table: &str,
            _rows: Vec<Vec<(String, Value<MockScalar>)>>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    let test = &plan.suites[0].tests[0];
    Interpreter::new(&plan.module, &MockRuntime)
        .eval_test(test, vec![], &mut EvalModifyHost)
        .expect("assert_err should catch dynamic mod::noop .one()");
}

// ============================================================================
// Decisions #6a & #6b: `table.insert(struct_value)` & shorthand runtime
// ============================================================================

#[test]
fn eval_modify_insert_struct_lowers_to_insert_values_with_params() {
    let src = r#"
import schema::accounts;

struct NewAccount {
    id: int,
    email: string,
    nickname: string,
}

struct GenericAccount<T> {
    id: T,
    email: string,
    nickname: Maybe<string>,
}

modify ins_struct(id: int, email: string, nickname: string) {
    let row = NewAccount { id, email, nickname };
    accounts.insert(row).on_conflict(:email, \(e, x) -> e { nickname: x.nickname }).returning(\r -> { id: r.id }).one()
}

modify ins_generic(id: int, email: string) {
    let row = GenericAccount { id, email, nickname: unknown };
    accounts.insert(row)
}
"#;
    let out = run_modify(
        src,
        "ins_struct",
        vec![int_v(42), str_v("a@b.com"), str_v("alice")],
    );
    match &out.plan.kind {
        ModPlanKind::InsertValues {
            columns,
            values,
            on_conflict,
        } => {
            assert_eq!(columns, &vec!["id", "email", "nickname"]);
            assert_eq!(values.len(), 3);
            assert!(on_conflict.is_some());
        }
        other => panic!("expected InsertValues, got {other:?}"),
    }
    assert_eq!(
        out.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(42)),
            ParamValue::Scalar(MockScalar::Str("a@b.com".to_string())),
            ParamValue::Scalar(MockScalar::Str("alice".to_string())),
        ]
    );
    assert_eq!(
        out.plan.returning.as_ref().unwrap().cardinality,
        RowCardinality::One
    );

    let out_gen = run_modify(src, "ins_generic", vec![int_v(7), str_v("g@b.com")]);
    match &out_gen.plan.kind {
        ModPlanKind::InsertValues {
            columns, values, ..
        } => {
            assert_eq!(columns, &vec!["id", "email", "nickname"]);
            assert_eq!(values.len(), 3);
        }
        other => panic!("expected InsertValues, got {other:?}"),
    }
    assert_eq!(
        out_gen.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(7)),
            ParamValue::Scalar(MockScalar::Str("g@b.com".to_string())),
            ParamValue::Unknown,
        ]
    );
}

#[test]
fn eval_bare_shorthand_and_block_disambiguation() {
    let src = r#"
import schema::orders;
import schema::users;

modify ins(id: int, amount: int) {
    orders.insert({ id, amount }).returning(\_ -> { id })
}

query q_map(id: int) {
    users.map(\r -> { id, r.name })
}

fn block_val() -> int {
    let id = 99;
    let v = { id };
    v
}
"#;
    let out = run_modify(src, "ins", vec![int_v(5), int_v(120)]);
    match &out.plan.kind {
        ModPlanKind::InsertValues {
            columns, values, ..
        } => {
            assert_eq!(columns, &vec!["id", "amount"]);
            assert_eq!(values.len(), 2);
        }
        other => panic!("expected InsertValues, got {other:?}"),
    }
    assert_eq!(
        out.params,
        vec![
            ParamValue::Scalar(MockScalar::Int(5)),
            ParamValue::Scalar(MockScalar::Int(120)),
            ParamValue::Scalar(MockScalar::Int(5)),
        ]
    );
    assert!(out.plan.returning.is_some());
    let m = compile_mod(src);
    let q_out = Interpreter::new(&m, &MockRuntime)
        .eval_query("q_map", vec![int_v(11)])
        .expect("q_map should succeed");
    assert_eq!(q_out.params, vec![ParamValue::Scalar(MockScalar::Int(11))]);
    assert_eq!(eval_fn_unit(src, "block_val"), int_v(99));
}

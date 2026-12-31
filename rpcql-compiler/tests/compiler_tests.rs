use rpcql_compiler::{compile, lexer, CompileOutput, Diagnostic};
use rpcql_core::{
    Catalog, CompiledModule, InterfaceSchema, InterfaceType, MockDialect, TableSchema, Type,
    FORMAT_VERSION,
};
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
            ("meta".to_string(), Type::scalar("json")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "orders",
        BTreeMap::from([
            ("order_id".to_string(), Type::int()),
            ("user_id".to_string(), Type::int()),
            ("amount".to_string(), Type::int()),
            ("note".to_string(), Type::maybe(Type::scalar("string"))),
            ("status".to_string(), Type::scalar("string")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "nullable_keys",
        BTreeMap::from([
            ("k".to_string(), Type::maybe(Type::int())),
            ("v".to_string(), Type::scalar("string")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "nullable_keys_b",
        BTreeMap::from([
            ("k".to_string(), Type::maybe(Type::int())),
            ("w".to_string(), Type::scalar("string")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "nonnull_keys_a",
        BTreeMap::from([
            ("k".to_string(), Type::int()),
            ("a".to_string(), Type::int()),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "nonnull_keys_b",
        BTreeMap::from([
            ("k".to_string(), Type::int()),
            ("b".to_string(), Type::int()),
        ]),
    ));
    cat
}

fn ok(src: &str) -> CompileOutput {
    let cat = test_catalog();
    match compile(src, &cat, &MockDialect) {
        Ok(out) => out,
        Err(errs) => {
            let formatted: Vec<String> = errs.iter().map(|e| e.format(src)).collect();
            panic!("expected compile success, got errors:\n{}", formatted.join("\n"));
        }
    }
}

fn err(src: &str) -> Vec<Diagnostic> {
    let cat = test_catalog();
    match compile(src, &cat, &MockDialect) {
        Ok(out) => panic!("expected compile error, but succeeded with {:#?}", out.interface),
        Err(errs) => errs,
    }
}

fn assert_err_contains(src: &str, needle: &str) {
    let errs = err(src);
    let joined = errs
        .iter()
        .map(|e| e.format(src))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains(needle),
        "expected error containing `{needle}`, got:\n{joined}"
    );
}

#[test]
fn worked_example_and_interface_json_roundtrip() {
    let src = r#"
import schema::users;
import schema::orders;

//// Plain four-slash comment is ignored.

/// Sorting choice for order summaries.
enum SortBy {
    /// Sort alphabetically by user name.
    Name,
    /// Sort by total spent descending.
    TotalDesc,
}

/// Filter options for summarizing orders.
struct OrderSummaryFilter {
    /// Optional minimum order amount.
    min_total: Maybe<int>,
    only_active_users: bool,
    sort_by: SortBy,
    limit: Maybe<int>,
    offset: int,
}

struct UnusedHelper {
    x: int,
}

fn paginate<R>(q: rel R, limit: Maybe<int>, offset: int) -> rel R {
    var out = q.offset(offset);
    if let n = limit {
        out = out.limit(n);
    }
    out
}

/// Summarizes orders per user.
query summarize_orders(opts: OrderSummaryFilter) {
    var u = users;
    if opts.only_active_users {
        u = u.filter(\row -> row.active);
    }

    var o = orders;
    if !is_unknown(opts.min_total) {
        o = o.filter(\row -> row.amount >= opts.min_total);
    }

    let joined = u.left_join(
        o,
        \(user, order) -> user.id == order.user_id,
        \(user, order) -> {
            user_id: user.id,
            name: user.name,
            amount: order.amount,
        },
    );

    let grouped = joined.group_by(
        :user_id,
        :name,
        \row -> {
            user_id: row.user_id,
            name: row.name,
            order_count: count(row.amount),
            total_spent: sum(row.amount),
        },
    );

    let sorted = match opts.sort_by {
        SortBy::Name => grouped.sort(:name asc),
        SortBy::TotalDesc => grouped.sort(:total_spent desc unknowns_last, :user_id asc),
    };

    paginate(sorted, opts.limit, opts.offset)
}
"#;
    let out = ok(src);
    assert_eq!(out.module.format_version, FORMAT_VERSION);
    assert_eq!(out.interface.format_version, FORMAT_VERSION);
    assert_eq!(out.interface.dialect, "mock");

    // Only reachable struct (`OrderSummaryFilter`) and enum (`SortBy`) are exported.
    assert_eq!(out.interface.structs.len(), 1);
    assert_eq!(out.interface.structs[0].name, "OrderSummaryFilter");
    assert_eq!(
        out.interface.structs[0].doc.as_deref(),
        Some("Filter options for summarizing orders.")
    );
    assert_eq!(
        out.interface.structs[0].fields[0].doc.as_deref(),
        Some("Optional minimum order amount.")
    );
    assert_eq!(out.interface.enums.len(), 1);
    assert_eq!(out.interface.enums[0].name, "SortBy");
    assert_eq!(
        out.interface.enums[0].doc.as_deref(),
        Some("Sorting choice for order summaries.")
    );

    // Query return type was inferred!
    let q = &out.interface.queries[0];
    assert_eq!(q.name, "summarize_orders");
    assert_eq!(q.doc.as_deref(), Some("Summarizes orders per user."));
    assert_eq!(
        q.returns.fields.get("order_count"),
        Some(&InterfaceType::Scalar {
            name: "int".to_string()
        })
    );
    assert_eq!(
        q.returns.fields.get("total_spent"),
        Some(&InterfaceType::Maybe {
            inner: Box::new(InterfaceType::Scalar {
                name: "int".to_string()
            })
        })
    );

    // JSON serialization round-trip for both artifacts.
    let mod_json = serde_json::to_string(&out.module).unwrap();
    let mod_back: CompiledModule = serde_json::from_str(&mod_json).unwrap();
    assert_eq!(out.module, mod_back);

    let iface_json = serde_json::to_string_pretty(&out.interface).unwrap();
    let iface_back: InterfaceSchema = serde_json::from_str(&iface_json).unwrap();
    assert_eq!(out.interface, iface_back);
}

#[test]
fn inferred_return_types_and_mutual_recursion() {
    ok(r#"
import schema::users;

fn is_even(n: int) {
    if n == 0 { true } else { is_odd(n - 1) }
}

fn is_odd(n: int) {
    if n == 0 { false } else { is_even(n - 1) }
}

fn noop() {
    let x = 1;
}

query q(n: int) {
    noop();
    let r = if is_even(n) { users } else { users.filter(\u -> u.active) };
    r.map(\u -> { id: u.id })
}
"#);
}

#[test]
fn query_rejects_non_serializable_return_types() {
    let scalar_out = ok("query answer() { 42 }");
    assert_eq!(
        scalar_out.interface.queries[0].return_type,
        Some(InterfaceType::Scalar {
            name: "int".to_string()
        })
    );
    assert_err_contains(
        r#"
fn helper(x: int) -> int { x }
query bad() { helper }
"#,
        "cannot return non-serializable type",
    );
    assert_err_contains(
        r#"
query bad() {
    var x = 1;
    &x
}
"#,
        "cannot return non-serializable type",
    );
}

#[test]
fn maybe_flattening_widening_and_3vl() {
    ok(r#"
import schema::users;

type Flat = Maybe<Maybe<int>>;

query q(opt: Maybe<int>) -> rel { id: int, label: Maybe<string> } {
    let x: Flat = 5;
    let y: Maybe<int> = x;
    let z: int = y ?? 0;
    let b: Maybe<bool> = (opt == 3) && true || !unknown;
    let _c: bool = b ?? false;
    let _d: bool = is_unknown(opt) || is_unknown(z);
    users
        .filter(\u -> u.age >= opt && !is_unknown(u.name))
        .map(\u -> {
            id: u.id,
            label: if u.age > 18 { "adult" } else { (unknown : Maybe<string>) },
        })
}
"#);

    // No implicit narrowing.
    assert_err_contains(
        r#"
fn bad(x: Maybe<int>) -> int { x }
"#,
        "type mismatch",
    );

    // Script `if` rejects `Maybe<bool>`.
    assert_err_contains(
        r#"
fn bad(x: Maybe<bool>) -> int { if x { 1 } else { 2 } }
"#,
        "plain type `bool`",
    );

    // Ambiguous bare `unknown` in map without annotation or ascription.
    assert_err_contains(
        r#"
import schema::users;
query bad() { users.map(\u -> { id: u.id, x: unknown }) }
"#,
        "cannot infer type",
    );
}

#[test]
fn list_membership_in_script_and_query() {
    ok(r#"
struct Filter {
    ids: List<int>,
    maybe_ages: List<Maybe<int>>,
}

query q(f: Filter) {
    import schema::users;
    let _s1: bool = 1 in f.ids;
    let _s2: Maybe<bool> = 1 in f.maybe_ages;
    let _s3: bool = 1 in [];
    let _s4: bool = !(2 in f.ids);
    users.filter(\u ->
        u.id in f.ids
        && u.name in ["alice", "bob"]
        && u.age in f.maybe_ages
        && u.id in []
    ).map(\u -> { id: u.id })
}
"#);

    // Capturing a List<int> directly as a value (not RHS of `in`) is rejected.
    assert_err_contains(
        r#"
query bad(ids: List<int>) {
    import schema::users;
    users.filter(\u -> is_unknown(ids))
}
"#,
        "cannot capture value",
    );
}

#[test]
fn enums_match_guards_and_exhaustiveness() {
    ok(r#"
enum Never {}
enum Mode {
    All,
    Min(int),
    Range { lo: int, hi: int },
}

fn absurd(n: Never) -> int {
    match n {}
}

fn describe(m: Mode, opt: Maybe<int>) -> int {
    let a = match m {
        Mode::All => 0,
        Mode::Min(x) if x > 10 => x,
        Mode::Min(x) | Mode::Range { lo: x, .. } => x,
    };
    let b = match opt {
        unknown => 0,
        0 => 1,
        n => n + 1,
    };
    a + b
}
"#);

    // Non-exhaustive enum match.
    assert_err_contains(
        r#"
enum E { A, B }
fn bad(e: E) -> int {
    match e { E::A => 1 }
}
"#,
        "non-exhaustive",
    );

    // Guarded arm does not satisfy exhaustiveness.
    assert_err_contains(
        r#"
enum E { A, B }
fn bad(e: E, flag: bool) -> int {
    match e {
        E::A => 1,
        E::B if flag => 2,
    }
}
"#,
        "non-exhaustive",
    );

    // Guarded `unknown` does not narrow subsequent `Maybe<int>` binding.
    assert_err_contains(
        r#"
fn bad(x: Maybe<int>, flag: bool) -> int {
    match x {
        unknown if flag => 0,
        n => n + 1,
    }
}
"#,
        "type mismatch",
    );

    // Guard must be plain `bool`.
    assert_err_contains(
        r#"
fn bad(x: int, g: Maybe<bool>) -> int {
    match x {
        n if g => n,
        n => n,
    }
}
"#,
        "match guard must have plain type `bool`",
    );

    // Or-pattern binding mismatch.
    assert_err_contains(
        r#"
enum E { A(int), B }
fn bad(e: E) -> int {
    match e {
        E::A(x) | E::B => x,
    }
}
"#,
        "same variables",
    );

    // Duplicate binding in pattern.
    assert_err_contains(
        r#"
fn bad(p: (int, int)) -> int {
    let (x, x) = p;
    x
}
"#,
        "duplicate binding",
    );
}

#[test]
fn if_let_and_let_else() {
    ok(r#"
import schema::users;
enum Filter { Any, MinAge(int) }

query q(f: Filter, lim: Maybe<int>) {
    var out = users;
    if let Filter::MinAge(a) = f {
        out = out.filter(\u -> u.age >= a);
    }
    let n = lim else {
        return out.map(\u -> { id: u.id });
    };
    out.limit(n).map(\u -> { id: u.id })
}
"#);

    // Non-diverging `let ... else`.
    assert_err_contains(
        r#"
fn bad(x: Maybe<int>) -> int {
    let n = x else {
        let _y = 1;
    };
    n
}
"#,
        "must diverge",
    );

    // Unparenthesized block expression in `let ... else` initializer.
    assert_err_contains(
        r#"
fn bad(x: Maybe<int>) -> int {
    let n = { x } else { return 0; };
    n
}
"#,
        "unparenthesized block expression",
    );

    // Parenthesized block expression works.
    ok(r#"
fn good(x: Maybe<int>) -> int {
    let n = ({ x }) else { return 0; };
    n
}
"#);
}

#[test]
fn typeof_and_imports() {
    ok(r#"
import schema::users;

fn only_active(q: typeof(users)) {
    q.filter(\u -> u.active)
}

query q() {
    import schema::*;
    // Explicit local shadows wildcard table `orders`.
    let orders = 5;
    only_active(users).limit(orders).map(\u -> { id: u.id })
}
"#);

    assert_err_contains(
        r#"
import schema::does_not_exist;
"#,
        "unknown table",
    );

    assert_err_contains(
        r#"
import schema::users;
import schema::users;
"#,
        "duplicate import",
    );

    assert_err_contains(
        r#"
import schema::users;
query bad() {
    users = users.filter(\u -> u.active);
    users
}
"#,
        "cannot assign to imported table",
    );
}

#[test]
fn struct_shorthand_destructuring_and_lexer_edge_cases() {
    // `is` and `not` are normal identifiers, `let a:int = 1;`, `t.0.1`, 1-tuple, struct shorthand.
    ok(r#"
struct Pair { a: int, b: string }

fn f(t: ((int, string),)) -> int {
    let a:int = t.0.0;
    let is = "ok";
    let not = 1;
    let p = Pair { a, b: is };
    let Pair { a: x, .. } = p;
    let add = fn(v) -> v + 1;
    let add2 = fn(v: int) -> int { v + 2 };
    add(x) + add2(not)
}
"#);

    // Stray doc comment rejected.
    assert_err_contains(
        r#"
/// stray
"#,
        "stray doc comment",
    );

    // Doc comment inside block rejected.
    assert_err_contains(
        r#"
fn bad() {
    /// not allowed here
    let _x = 1;
}
"#,
        "doc comment is only allowed",
    );

    // Whitespace between `:` and field selector rejected.
    assert_err_contains(
        r#"
import schema::users;
query bad() { users.sort(: id) }
"#,
        "whitespace is not allowed",
    );

    // `t.0.1` lexes as Ident, Dot, IntLit(0), Dot, IntLit(1).
    let toks = lexer::lex("t.0.1").unwrap();
    assert_eq!(toks.len(), 6); // includes Eof
}

#[test]
fn record_updates_value_and_type() {
    ok(r#"
import schema::users;

type Base = { a: int, b: string, c: bool };
type Swapped = Base { a => b, b => a, -c, d: int };

query q() -> rel Swapped {
    users.map(\u -> { a: u.id, b: u.name, c: u.active })
         .map(\r -> r { a => b, b => a, -c, d: 1 })
         .map(\r -> r { d: 2 }) // overwrite allowed
}
"#);

    // Rename clobbering existing untouched field.
    assert_err_contains(
        r#"
type Base = { a: int, b: int };
type Bad = Base { a => b };
"#,
        "would overwrite existing field",
    );

    // Duplicate target.
    assert_err_contains(
        r#"
type Base = { a: int, b: int };
type Bad = Base { a => c, b => c };
"#,
        "duplicate target field",
    );

    // Missing source field.
    assert_err_contains(
        r#"
type Base = { a: int };
type Bad = Base { -missing };
"#,
        "unknown field `missing`",
    );

    // Cyclic type alias.
    assert_err_contains(
        r#"
type A = B;
type B = A;
"#,
        "cyclic type alias",
    );
}

#[test]
fn joins_and_same_name_equi_join_merging() {
    // Inner join on Maybe<int> == Maybe<int> narrows merged `k` to `int`!
    let out = ok(r#"
import schema::nullable_keys;
import schema::nullable_keys_b;
query q() -> rel { k: int, v: string, w: string } {
    nullable_keys
        .inner_join(nullable_keys_b, \(a, b) -> a.k == b.k)
        .map(\r -> { k: r.k, v: r.v, w: r.w })
}
"#);
    assert_eq!(out.interface.queries[0].returns.fields.len(), 3);

    // Left join preserves R1[f] (`int`), outer join on non-null + non-null stays `int`.
    ok(r#"
import schema::users;
import schema::orders;
import schema::nonnull_keys_a;
import schema::nonnull_keys_b;

query q_left() -> rel { user_id: int, id: int, name: string, active: bool, age: Maybe<int>, meta: json, order_id: Maybe<int>, amount: Maybe<int>, note: Maybe<string>, status: Maybe<string> } {
    users
        .left_join(orders, \(u, o) -> o.user_id == u.user_id && o.amount > 0)
        .map(\r -> {
            user_id: r.user_id,
            id: r.id,
            name: r.name,
            active: r.active,
            age: r.age,
            meta: r.meta,
            order_id: r.order_id,
            amount: r.amount,
            note: r.note,
            status: r.status,
        })
}

query q_outer() -> rel { k: int, a: Maybe<int>, b: Maybe<int> } {
    nonnull_keys_a
        .outer_join(nonnull_keys_b, \(x, y) -> x.k == y.k)
        .map(\r -> { k: r.k, a: r.a, b: r.b })
}
"#);

    // Outer join with Maybe + non-null yields Maybe<int>.
    ok(r#"
import schema::nonnull_keys_a;
import schema::nullable_keys;
query q() -> rel { k: Maybe<int>, a: Maybe<int>, v: Maybe<string> } {
    nonnull_keys_a
        .outer_join(nullable_keys, \(x, y) -> x.k == y.k)
        .map(\r -> { k: r.k, a: r.a, v: r.v })
}
"#);

    // Non-`==` / `||` predicate does NOT auto-merge -> collision error.
    assert_err_contains(
        r#"
import schema::users;
import schema::orders;
query bad() {
    users.inner_join(orders, \(u, o) -> u.user_id == o.user_id || u.active)
}
"#,
        "duplicate field `user_id`",
    );

    // Cross join with overlapping field fails without projection.
    assert_err_contains(
        r#"
import schema::users;
import schema::orders;
query bad() {
    users.cross_join(orders)
}
"#,
        "duplicate field `user_id`",
    );
}

#[test]
fn group_by_and_aggregate_rules() {
    ok(r#"
import schema::orders;

query q() {
    let is_big = \o -> o.amount > 100;
    let by_user = orders.group_by(:user_id, \o -> {
        user_id: o.user_id,
        n: count(),
        big_n: count(if is_big(o) { 1 } else { (unknown : Maybe<int>) }),
        avg_amt: avg(o.amount),
    });
    by_user.aggregate(\r -> {
        users: count(),
        max_n: max(r.n),
    })
}
"#);

    // Non-grouping field directly referenced at group level.
    assert_err_contains(
        r#"
import schema::orders;
query bad() {
    orders.group_by(:user_id, \o -> { user_id: o.user_id, amt: o.amount })
}
"#,
        "non-grouping field `amount`",
    );

    // Nested aggregate.
    assert_err_contains(
        r#"
import schema::orders;
query bad() {
    orders.aggregate(\o -> { x: sum(max(o.amount)) })
}
"#,
        "nested aggregate",
    );

    // Aggregate outside group_by/aggregate.
    assert_err_contains(
        r#"
import schema::orders;
query bad() {
    orders.filter(\o -> count() > 1)
}
"#,
        "only allowed inside `group_by`, `aggregate`, or `window`",
    );
}

#[test]
fn captured_callback_inlining_and_staging() {
    ok(r#"
import schema::users;
import schema::orders;

query q(names: List<string>) {
    var pred = \u -> false;
    for name in names {
        let prev = pred;
        pred = \u -> prev(u) || u.name == name;
    }
    let join_pred = \(u, o) -> u.id == o.user_id;
    users
        .filter(pred)
        .inner_join(orders, \(u, o) -> join_pred(u, o), \(u, o) -> { name: u.name, amount: o.amount })
}
"#);

    // Calling script `fn` inside `qexpr` is forbidden.
    assert_err_contains(
        r#"
import schema::users;
fn helper(x: int) -> int { x + 1 }
query bad() {
    users.filter(\u -> helper(u.id) > 0)
}
"#,
        "cannot call script function `helper` inside a query expression",
    );

    // Method syntax on `List` is forbidden.
    assert_err_contains(
        r#"
fn bad(xs: List<int>) -> int { xs.len() }
"#,
        "scripts do not support method syntax",
    );
}

#[test]
fn set_ops_sort_and_control_flow_errors() {
    // Field-order independent set op.
    ok(r#"
import schema::users;
query q() {
    let a = users.map(\u -> { x: u.id, y: u.name });
    let b = users.map(\u -> { y: u.name, x: u.id });
    a.union(b).distinct()
}
"#);

    // Non-orderable sort column (`json`).
    assert_err_contains(
        r#"
import schema::users;
query bad() { users.sort(:meta) }
"#,
        "non-orderable field",
    );

    // `limit` rejects `Maybe<int>`.
    assert_err_contains(
        r#"
import schema::users;
query bad(n: Maybe<int>) { users.limit(n) }
"#,
        "`limit` expects plain `int`",
    );

    // `break` outside loop.
    assert_err_contains(
        r#"
fn bad() { break; }
"#,
        "`break` is only allowed inside a loop",
    );

    // Assigning to immutable `let`.
    assert_err_contains(
        r#"
fn bad() {
    let x = 1;
    x = 2;
}
"#,
        "immutable binding",
    );

    // Return type followed by `{ -x }` is parsed as block body, not record type update.
    ok(r#"
fn neg(x: int) -> int { -x }
"#);

    // Return type with record type update followed by block body.
    ok(r#"
import schema::users;
type Base = { a: int, b: string };
query q() -> rel Base {-b} {
    users.map(\u -> { a: u.id })
}
"#);

    // Standalone callback whose record type is never constrained reports an error.
    assert_err_contains(
        r#"
fn bad() {
    let _f = \r -> r.foo > 1;
}
"#,
        "cannot infer record type",
    );

    // Wrong callback parameter type passed to `filter`.
    assert_err_contains(
        r#"
import schema::users;
query bad() {
    let f = \r: { nope: int } -> r.nope > 1;
    users.filter(f)
}
"#,
        "callback parameter mismatch",
    );

    // Cannot take address of immutable `let` binding.
    assert_err_contains(
        r#"
fn bad() -> *int {
    let x = 1;
    &x
}
"#,
        "cannot take address of immutable binding",
    );

    // Cannot pass `*T` as a `query` RPC parameter.
    assert_err_contains(
        r#"
import schema::users;
query bad(p: *int) { users.limit(*p) }
"#,
        "not allowed",
    );

    // Cannot order pointers.
    assert_err_contains(
        r#"
fn bad(a: *int, b: *int) -> bool { a < b }
"#,
        "do not support ordering",
    );

    // Cannot put `*T` in a record field.
    assert_err_contains(
        r#"
type Bad = { p: *int };
"#,
        "column type",
    );

    // Cannot capture `*int` directly without dereferencing.
    assert_err_contains(
        r#"
import schema::users;
query bad() {
    var x = 1;
    let p = &x;
    users.filter(\u -> u.id == p)
}
"#,
        "cannot capture value",
    );

    // Double-reference `let pp = &(&x)` and auto-deref on `let` pointer binding.
    ok(r#"
struct S { a: int }
fn good() {
    var x = 1;
    let p = &x;
    *p = 2;
    let _pp = &(&x);
    let sp = &S { a: 3 };
    sp.a = 4;
    let _pa = &sp.a;
}
"#);
}

#[test]
fn top_level_query_requires_explicit_projection() {
    let rejected = [
        "import schema::users; query q() { users }",
        "import schema::users; query q() { users.filter(\\u -> u.active) }",
        "import schema::users; query q() { users.map(\\u -> u) }",
        "import schema::users; query q() { users.map(\\u -> u { extra: 1 }) }",
        "import schema::users; import schema::orders; query q() { users.left_join(orders, \\(u, o) -> u.user_id == o.user_id) }",
        "import schema::users; query q(b: bool) { if b { users.map(\\u -> { id: u.id, user_id: u.user_id, name: u.name, active: u.active, age: u.age, meta: u.meta }) } else { users.map(\\u -> u) } }",
        "import schema::users; query q(b: bool) { if b { return users; } users.map(\\u -> { id: u.id, user_id: u.user_id, name: u.name, active: u.active, age: u.age, meta: u.meta }) }",
    ];
    for src in rejected {
        assert_err_contains(src, "must explicitly project its output columns");
    }

    // Allowed forms: explicit record literal, post-projection filter/sort/limit, record update
    // on an already-explicit relation, group_by, aggregate, join of two explicit relations, and
    // unprojected helper `fn`.
    ok(r#"
import schema::users;
import schema::orders;

fn active_users() { users.filter(\u -> u.active) }

query q1() { active_users().map(\u -> { id: u.id }).sort(:id asc).limit(5) }
query q2() { users.map(\u -> { id: u.id }).map(\r -> r { id => uid, extra: 1 }) }
query q3() { users.group_by(:active, \g -> { active: g.active, n: count() }) }
query q4() { users.aggregate(\_ -> { n: count() }) }
query q5() {
    let u = users.map(\u -> { user_id: u.user_id, name: u.name });
    let o = orders.map(\o -> { user_id: o.user_id, amount: o.amount });
    u.left_join(o, \(x, y) -> x.user_id == y.user_id)
}
"#);
}

#[test]
fn referenced_schema_tracks_only_used_tables_and_columns() {
    let out = ok(r#"
import schema::users;
import schema::orders;

fn unused_helper() {
    orders.filter(\o -> o.note == "never")
}

query q(names: List<string>) {
    var pred = \u -> u.active;
    for n in names {
        let prev = pred;
        pred = \u -> prev(u) || u.name == n;
    }
    users.filter(pred).sort(:age asc).map(\u -> { id: u.id })
}

query cnt() {
    orders.aggregate(\_ -> { n: count() })
}
"#);
    let r = &out.module.referenced_schema;
    // Full catalog is still retained alongside referenced_schema.
    assert!(out.module.schema.get("users").unwrap().columns.contains_key("meta"));
    assert!(out.module.schema.get("nullable_keys").is_some());

    // Unreferenced table omitted.
    assert!(r.get("nullable_keys").is_none());

    // Only `id`, `active`, `name`, `age` referenced on `users` (`user_id` and `meta` omitted).
    let u_cols: Vec<&String> = r.get("users").unwrap().columns.keys().collect();
    assert_eq!(u_cols, vec!["active", "age", "id", "name"]);

    // `orders` is referenced by `count()` with 0 columns (`unused_helper` is unreachable).
    let o_tbl = r.get("orders").unwrap();
    assert!(o_tbl.columns.is_empty());
}

#[test]
fn modify_insert_update_returning_and_validation() {
    let mut cat = Catalog::new();
    let mut tbl = TableSchema::new(
        "items",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
            ("note".to_string(), Type::maybe(Type::scalar("string"))),
            ("status".to_string(), Type::scalar("string")),
            ("label".to_string(), Type::scalar("string")),
        ]),
    );
    tbl.defaults.insert("id".to_string());
    tbl.defaults.insert("status".to_string());
    tbl.defaults.insert("label".to_string());
    tbl.generated.insert("label".to_string());
    cat.add_table(tbl);

    let ok_src = r#"
import schema::items;

type ItemRow = { id: int, name: string, note: Maybe<string>, status: string, label: string };

modify add_item(name: string) -> mod rel { id: int, status: string } {
    items.insert({ name: name }).returning(\row -> { id: row.id, status: row.status })
}

modify add_item_with_note(name: string, note: string) {
    items.insert({ name: name, note: note })
}

modify copy_items() {
    items.insert(items.map(\row -> { name: row.name, note: row.note }))
}

modify rename_item(target_id: int, new_name: string) {
    items
        .filter(\row -> row.id == target_id)
        .update(\row -> row { name: new_name, note: "updated" })
        .returning(\row -> { id: row.id, name: row.name })
}

modify dynamic_patch(target_id: int, maybe_name: Maybe<string>) {
    var updater: \ItemRow -> ItemRow = \row -> row;
    if let new_name = maybe_name {
        let prev = updater;
        updater = \row -> prev(row) { name: new_name };
    }
    items.filter(\row -> row.id == target_id).update(updater)
}
"#;
    let out = compile(ok_src, &cat, &MockDialect).unwrap_or_else(|errs| {
        panic!(
            "expected compile ok:\n{}",
            errs.iter().map(|e| e.format(ok_src)).collect::<Vec<_>>().join("\n")
        )
    });
    assert_eq!(out.module.modifications.len(), 5);
    assert_eq!(out.interface.modifications.len(), 5);
    assert!(matches!(
        out.interface.modifications[0].returns,
        rpcql_core::InterfaceModReturn::Rows { .. }
    ));
    assert_eq!(
        out.interface.modifications[1].returns,
        rpcql_core::InterfaceModReturn::Count
    );
    // `label` was never referenced or written.
    let ref_items = out.module.referenced_schema.get("items").unwrap();
    assert!(!ref_items.columns.contains_key("label"));
    assert!(ref_items.columns.contains_key("name"));
    assert!(ref_items.columns.contains_key("note"));
    assert!(ref_items.columns.contains_key("status"));
    assert!(ref_items.columns.contains_key("id"));

    let check_err = |src: &str, needle: &str| {
        let errs = compile(src, &cat, &MockDialect)
            .expect_err(&format!("expected error containing `{needle}`"));
        let msg = errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n");
        assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
    };

    check_err(
        "import schema::items;\nmodify m() { items.insert({}) }",
        "missing required column `name`",
    );
    check_err(
        "import schema::items;\nmodify m() { items.insert({ name: \"a\", label: \"x\" }) }",
        "cannot insert into generated column",
    );
    check_err(
        "import schema::items;\nmodify m() { items.filter(\\_ -> true).insert({ name: \"a\" }) }",
        "directly on an imported base table",
    );
    check_err(
        "import schema::items;\nmodify m() { items.insert(items) }",
        "explicitly projected source relation",
    );
    check_err(
        "import schema::items;\nmodify m() { items.update(\\r -> r { name: \"a\" }) }",
        "at least one `.filter(...)`",
    );
    check_err(
        "import schema::items;\nmodify m() { items.filter(\\_ -> true).update(\\r -> r {}) }",
        "must assign at least one column",
    );
    check_err(
        "import schema::items;\nmodify m() { items.filter(\\_ -> true).update(\\r -> r { label: \"x\" }) }",
        "cannot update generated column",
    );
    check_err(
        "import schema::items;\nmodify m() { items.insert({ name: \"a\" }).returning(\\r -> r) }",
        "explicitly project its output columns",
    );
    check_err(
        "import schema::items;\nquery q() { items.insert({ name: \"a\" }) }",
        "cannot return non-serializable type",
    );
    check_err(
        "import schema::items;\nmodify m() { items.map(\\r -> { id: r.id }) }",
        "must return `mod int` or a concrete `mod rel {...}`",
    );
}

#[test]
fn composite_query_returns_first_one_and_validation() {
    let out = ok(r#"
import schema::users;
import schema::orders;

struct UserPage {
    user: One<{ id: int, name: string }>,
    latest_order: First<{ order_id: int }>,
    orders: rel { order_id: int, amount: int },
    label: string,
}

enum Lookup {
    Empty,
    Found(First<{ id: int }>),
    Detailed { user: One<{ id: int }>, note: string },
}

query plain() {
    users.map(\u -> { id: u.id })
}

query get_user(id: int) -> First<{ id: int, name: string }> {
    users.filter(\u -> u.id == id).map(\u -> { id: u.id, name: u.name }).first()
}

query require_user(id: int) -> One<{ id: int }> {
    users.filter(\u -> u.id == id).map(\u -> { id: u.id }).one()
}

query user_page(id: int) -> UserPage {
    UserPage {
        user: users.filter(\u -> u.id == id).map(\u -> { id: u.id, name: u.name }).one(),
        latest_order: orders.filter(\o -> o.user_id == id).sort(:order_id desc).map(\o -> { order_id: o.order_id }).first(),
        orders: orders.filter(\o -> o.user_id == id).map(\o -> { order_id: o.order_id, amount: o.amount }),
        label: "ok",
    }
}

query optional_orders(id: int, include: bool) {
    if include {
        orders.filter(\o -> o.user_id == id).map(\o -> { order_id: o.order_id })
    } else {
        unknown
    }
}

query lookup(mode: int, id: int) -> Lookup {
    if mode == 0 {
        Lookup::Empty
    } else if mode == 1 {
        Lookup::Found(users.filter(\u -> u.id == id).map(\u -> { id: u.id }).first())
    } else {
        Lookup::Detailed {
            user: users.filter(\u -> u.id == id).map(\u -> { id: u.id }).one(),
            note: "detail",
        }
    }
}

query tuple_and_list() {
    let a = users.map(\u -> { id: u.id });
    let b = users.filter(\u -> u.active).map(\u -> { id: u.id });
    (a.first(), [a, b], 7)
}
"#);

    // Plain `rel R` keeps `return_type: None` and omits it from serialized JSON.
    let plain = out.interface.queries.iter().find(|q| q.name == "plain").unwrap();
    assert!(plain.return_type.is_none());
    let plain_json = serde_json::to_value(plain).unwrap();
    assert!(plain_json.get("return_type").is_none());

    // `First<R>` and `One<R>` set `return_type` with matching cardinality.
    let get_user = out.interface.queries.iter().find(|q| q.name == "get_user").unwrap();
    assert_eq!(
        get_user.return_type,
        Some(InterfaceType::Rel {
            row: BTreeMap::from([
                ("id".to_string(), InterfaceType::Scalar { name: "int".to_string() }),
                ("name".to_string(), InterfaceType::Scalar { name: "string".to_string() }),
            ]),
            cardinality: rpcql_core::RowCardinality::Optional,
        })
    );
    let req_user = out.interface.queries.iter().find(|q| q.name == "require_user").unwrap();
    assert!(matches!(
        req_user.return_type,
        Some(InterfaceType::Rel {
            cardinality: rpcql_core::RowCardinality::One,
            ..
        })
    ));

    // Referenced schema tracks columns inside composite returns and omits unreferenced ones.
    let ref_users = out.module.referenced_schema.get("users").unwrap();
    assert!(ref_users.columns.contains_key("id"));
    assert!(ref_users.columns.contains_key("name"));
    assert!(ref_users.columns.contains_key("active"));
    assert!(!ref_users.columns.contains_key("age"));
    assert!(!ref_users.columns.contains_key("meta"));

    // Implicit `SELECT *` is still rejected inside `first()`, structs, enums, tuples, lists, `append`, and `Maybe`.
    assert_err_contains(
        r#"
import schema::users;
query bad() { users.first() }
"#,
        "explicit",
    );
    assert_err_contains(
        r#"
import schema::users;
struct Wrap { r: typeof(users) }
query bad() { Wrap { r: users } }
"#,
        "explicit",
    );
    assert_err_contains(
        r#"
import schema::users;
enum Wrap { One(typeof(users)) }
query bad() { Wrap::One(users) }
"#,
        "explicit",
    );
    assert_err_contains(
        r#"
import schema::users;
query bad() { (1, users) }
"#,
        "explicit",
    );
    assert_err_contains(
        r#"
import schema::users;
query bad() { [users] }
"#,
        "explicit",
    );
    assert_err_contains(
        r#"
import schema::users;
query bad(flag: bool) { if flag { users } else { unknown } }
"#,
        "explicit",
    );

    // `First` / `One` cannot have relational ops chained on them or be used as query params.
    assert_err_contains(
        r#"
import schema::users;
query bad() { users.map(\u -> { id: u.id }).first().filter(\u -> u.id == 1) }
"#,
        "",
    );
    assert_err_contains(
        r#"
query bad(r: First<{ id: int }>) { 1 }
"#,
        "",
    );
    assert_err_contains(
        r#"
query bad(r: One<{ id: int }>) { 1 }
"#,
        "",
    );
}

#[test]
fn inline_schema_table_references_without_import() {
    let out = ok(r#"
fn only_active(r: typeof(schema::users)) {
    r.filter(\u -> u.active)
}

query active_names() {
    only_active(schema::users).map(\u -> { id: u.id, name: u.name })
}

query with_shadowed_local(users: int) {
    schema::users.filter(\u -> u.id == users).map(\u -> { id: u.id })
}

modify add_user(id: int, user_id: int, name: string, meta: json) {
    schema::users.insert({ id: id, user_id: user_id, name: name, active: true, age: unknown, meta: meta })
}

modify deactivate_user(id: int) {
    schema::users.filter(\u -> u.id == id).update(\u -> u { active: false })
}

modify delete_user(id: int) {
    schema::users.filter(\u -> u.id == id).delete()
}
"#);

    let ref_users = out.module.referenced_schema.get("users").unwrap();
    assert!(ref_users.columns.contains_key("id"));
    assert!(ref_users.columns.contains_key("name"));
    assert!(ref_users.columns.contains_key("active"));

    assert_err_contains(
        "query bad() { schema::nonexistent.map(\\r -> { id: r.id }) }",
        "unknown table `nonexistent` in database catalog",
    );
    assert_err_contains(
        "query bad() { schema::users }",
        "explicit",
    );
    // Wildcard is only valid in `import schema::*;`, not inline.
    assert_err_contains(
        "query bad() { schema::* }",
        "",
    );
}

#[test]
fn window_functions_typing_frames_and_validation() {
    let out = ok(r#"
query ranked() -> rel {
    order_id: int,
    rn: int,
    r: int,
    dr: int,
    bucket: int,
    pr: float64,
    cd: float64,
    prev_opt: Maybe<int>,
    prev_nonnull: int,
    prev_note: Maybe<string>,
    running: Maybe<int>,
    first_amt: Maybe<int>,
    last_amt: Maybe<int>,
    second_amt: Maybe<int>,
} {
    schema::orders.window(
        partition(:user_id),
        sort(:amount desc unknowns_last, :order_id asc),
        rows(..=@),
        \o -> {
            order_id: o.order_id,
            rn: row_number(),
            r: rank(),
            dr: dense_rank(),
            bucket: ntile(4),
            pr: percent_rank(),
            cd: cume_dist(),
            prev_opt: lag(o.amount, 1),
            prev_nonnull: lag(o.amount, 1, 0),
            prev_note: lag(o.note, 1, "none"),
            running: sum(o.amount),
            first_amt: first_value(o.amount),
            last_amt: last_value(o.amount),
            second_amt: nth_value(o.amount, 2),
        },
    )
}

query top_per_user() {
    schema::orders
        .window(sort(:amount desc), partition(:user_id), \o -> o { rn: row_number() })
        .filter(\o -> o.rn == 1)
        .map(\o -> { order_id: o.order_id })
}

query all_rows_agg() {
    schema::orders.window(rows(..=), \o -> { order_id: o.order_id, total: sum(o.amount) })
}

query range_offset() {
    schema::orders.window(sort(:amount asc), range(@-10..=@+5), \o -> { order_id: o.order_id, s: sum(o.amount) })
}
"#);

    let ref_orders = out.module.referenced_schema.get("orders").unwrap();
    assert!(ref_orders.columns.contains_key("user_id"));
    assert!(ref_orders.columns.contains_key("amount"));
    assert!(ref_orders.columns.contains_key("order_id"));
    assert!(ref_orders.columns.contains_key("note"));
    assert!(!ref_orders.columns.contains_key("status"));

    // Order-sensitive window functions require `sort(...)`.
    assert_err_contains(
        "query bad() { schema::orders.window(partition(:user_id), \\o -> { rn: row_number() }) }",
        "requires a `sort(...)` clause",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(\\o -> { p: lag(o.amount) }) }",
        "requires a `sort(...)` clause",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(\\o -> { l: last_value(o.amount) }) }",
        "requires a `sort(...)` clause",
    );

    // `count_distinct` rejected in `window`.
    assert_err_contains(
        "query bad() { schema::orders.window(\\o -> { c: count_distinct(o.user_id) }) }",
        "count_distinct",
    );

    // Window functions outside `window` or inside `group_by`.
    assert_err_contains(
        "query bad() { schema::orders.map(\\o -> { rn: row_number() }) }",
        "only allowed inside `window`",
    );
    assert_err_contains(
        "query bad() { schema::orders.group_by(:user_id, \\o -> { rn: row_number() }) }",
        "only allowed inside `window`",
    );

    // Nested window / aggregate calls forbidden.
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc), \\o -> { x: sum(row_number()) }) }",
        "nested",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc), \\o -> { x: lag(sum(o.amount), 1) }) }",
        "nested",
    );

    // Reversed frames rejected.
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc), rows(@-1..=@-3), \\o -> { s: sum(o.amount) }) }",
        "frame start cannot follow frame end",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc), rows(@..=@-1), \\o -> { s: sum(o.amount) }) }",
        "frame start cannot follow frame end",
    );

    // `range` with explicit offset requires a single numeric `sort` key.
    assert_err_contains(
        "query bad() { schema::orders.window(range(@-5..=@), \\o -> { s: sum(o.amount) }) }",
        "single `sort(...)` key",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc, :order_id asc), range(@-5..=@), \\o -> { s: sum(o.amount) }) }",
        "single `sort(...)` key",
    );
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:status asc), range(@-5..=@), \\o -> { s: sum(o.amount) }) }",
        "numeric `sort` key",
    );

    // Record update on implicit base table stays implicit at top level.
    assert_err_contains(
        "query bad() { schema::orders.window(sort(:amount asc), \\o -> o { rn: row_number() }) }",
        "explicit",
    );
}

#[test]
fn suite_does_not_affect_production_module_hash_and_validates_errors() {
    let base_src = r#"
query list_users() {
    schema::users.map(\u -> { id: u.id, name: u.name })
}
"#;
    let with_suite_src = r#"
query list_users() {
    schema::users.map(\u -> { id: u.id, name: u.name })
}

suite user_tests {
    db seed {
        users {
            { id: 1, user_id: 1, name: "fred", active: true, meta: "m" },
        }
    }

    test basic() using seed {
        let rows = list_users();
        assert_eq(len(rows), 1);
    }
}
"#;
    let cat = test_catalog();
    let out_base = compile(base_src, &cat, &MockDialect).unwrap();
    let out_suite = compile(with_suite_src, &cat, &MockDialect).unwrap();
    assert_eq!(out_base.interface.content_hash, out_suite.interface.content_hash);
    assert_eq!(out_base.module, out_suite.module);

    let check_test_err = |src: &str, needle: &str| {
        let errs = rpcql_compiler::compile_for_tests(
            src,
            Vec::new(),
            &rpcql_compiler::NoopModuleLoader,
            &cat,
            &MockDialect,
        )
        .expect_err(&format!("expected error containing `{needle}`"));
        let msg = errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n");
        assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
    };

    // Parameterized test missing `params { ... }`.
    check_test_err(
        "suite s { test t(x: int) { assert(x == 1); } }",
        "requires a `params { ... }` block",
    );
    // Non-parameterized test with `params { ... }`.
    check_test_err(
        "suite s { test t() { assert(true); } params { \"a\": 1 } }",
        "cannot have a `params { ... }` block",
    );
    // Duplicate case labels.
    check_test_err(
        "suite s { test t(x: int) { assert(x == 1); } params { \"a\": 1, \"a\": 2 } }",
        "duplicate case label",
    );
    // Cyclic `db ... from`.
    check_test_err(
        "suite s { db a from b {} db b from a {} }",
        "cyclic `db ... from`",
    );
    // Missing required non-nullable column in seed.
    check_test_err(
        "suite s { db a { users { { id: 1 } } } }",
        "missing required column",
    );
    // `seed` and anonymous record literal rejected outside `test`.
    assert_err_contains(
        "fn f() { seed users { { id: 1 } }; }",
        "only allowed inside `suite` `test` blocks",
    );
    assert_err_contains(
        "fn f() { { id: 1 } }",
        "only allowed inside query expressions and `suite` `test` blocks",
    );
    // `db` cannot be imported at module top level.
    let mut loader = rpcql_compiler::MemoryModuleLoader::new();
    loader.insert(
        vec!["fix".to_string()],
        "suite s { db base {} }".to_string(),
    );
    assert!(rpcql_compiler::compile_with_loader(
        "import fix::s::base;",
        &loader,
        &cat,
        &MockDialect
    )
    .is_err());
}

use rpcql_compiler::ast::{Expr, ExprKind, Item, QExpr, QExprKind, RelOpCall, Stmt};
use rpcql_compiler::pretty::{format_source, pretty_program, strip_spans};
use rpcql_compiler::token::TokenKind;
use rpcql_compiler::{
    compile, compile_for_tests, lexer, parser, CompileOutput, CompileResult, NoopModuleLoader,
};
use rpcql_core::{
    BinOp, Catalog, CompiledTestPlan, InterfaceModReturn, MockDialect, RowCardinality, TableSchema,
    Type,
};
use std::collections::{BTreeMap, BTreeSet};

const ALL_RESERVED_KEYWORDS: &[&str] = &[
    "break", "continue", "else", "enum", "false", "fn", "for", "if", "import", "in", "let",
    "match", "mod", "modify", "query", "rel", "return", "schema", "struct", "suite", "true",
    "type", "typeof", "unknown", "var", "while",
];

fn catalog() -> Catalog {
    let mut cat = Catalog::new();
    cat.add_table(TableSchema::new(
        "users",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
            ("password_hash".to_string(), Type::scalar("string")),
            ("age".to_string(), Type::maybe(Type::int())),
            ("meta".to_string(), Type::scalar("json")),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "profiles",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("name".to_string(), Type::scalar("string")),
            ("bio".to_string(), Type::scalar("string")),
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
            ("display".to_string(), Type::scalar("string")),
        ]),
    );
    accounts.defaults = BTreeSet::from(["role".to_string()]);
    accounts.generated = BTreeSet::from(["display".to_string()]);
    cat.add_table(accounts);

    cat.add_table(TableSchema::new(
        "type",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("type".to_string(), Type::scalar("string")),
            ("in".to_string(), Type::int()),
        ]),
    ));
    cat.add_table(TableSchema::new(
        "items",
        BTreeMap::from([
            ("id".to_string(), Type::int()),
            ("rowof".to_string(), Type::scalar("string")),
        ]),
    ));
    cat
}

fn render<T>(res: &CompileResult<T>) -> String {
    match res {
        Ok(_) => String::new(),
        Err(errs) => errs
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[track_caller]
fn ok(src: &str) -> CompileOutput {
    let res = compile(src, &catalog(), &MockDialect);
    let msg = render(&res);
    res.unwrap_or_else(|_| panic!("expected compile success, got:\n{msg}\nsource:\n{src}"))
}

#[track_caller]
fn fails(src: &str, needle: &str) {
    let res = compile(src, &catalog(), &MockDialect);
    assert!(
        res.is_err(),
        "expected compile error containing `{needle}`, got Ok\nsource:\n{src}"
    );
    let msg = render(&res);
    assert!(
        msg.contains(needle),
        "expected error containing `{needle}`, got:\n{msg}\nsource:\n{src}"
    );
}

#[track_caller]
fn fails_any(src: &str) {
    let res = compile(src, &catalog(), &MockDialect);
    assert!(res.is_err(), "expected compile error, got Ok\nsource:\n{src}");
}

#[track_caller]
fn suite_ok(src: &str) -> CompiledTestPlan {
    let res = compile_for_tests(src, Vec::new(), &NoopModuleLoader, &catalog(), &MockDialect);
    let msg = render(&res);
    res.unwrap_or_else(|_| panic!("expected suite compile success, got:\n{msg}\nsource:\n{src}"))
}

#[track_caller]
fn suite_fails(src: &str, needle: &str) {
    let res = compile_for_tests(src, Vec::new(), &NoopModuleLoader, &catalog(), &MockDialect);
    assert!(
        res.is_err(),
        "expected suite compile error containing `{needle}`, got Ok\nsource:\n{src}"
    );
    let msg = render(&res);
    assert!(
        msg.contains(needle),
        "expected error containing `{needle}`, got:\n{msg}\nsource:\n{src}"
    );
}

fn parse(src: &str) -> CompileResult<rpcql_compiler::ast::Program> {
    parser::parse(lexer::lex(src)?)
}

#[track_caller]
fn parse_fails(src: &str, needle: &str) {
    let res = parse(src);
    assert!(
        res.is_err(),
        "expected parse error containing `{needle}`, got Ok\nsource:\n{src}"
    );
    let msg = render(&res);
    assert!(
        msg.contains(needle),
        "expected parse error containing `{needle}`, got:\n{msg}\nsource:\n{src}"
    );
}

#[track_caller]
fn lex_fails(src: &str, needle: &str) {
    let res = lexer::lex(src);
    assert!(
        res.is_err(),
        "expected lex error containing `{needle}`, got Ok for {src:?}"
    );
    let msg = render(&res);
    assert!(
        msg.contains(needle),
        "expected lex error containing `{needle}`, got:\n{msg}\ninput: {src:?}"
    );
}

#[track_caller]
fn roundtrip(src: &str) -> String {
    let first = parse(src).unwrap_or_else(|e| panic!("source must parse: {e:?}\nsource:\n{src}"));
    let printed = pretty_program(&first);
    let second = parse(&printed)
        .unwrap_or_else(|e| panic!("printed must parse: {e:?}\nprinted:\n{printed}"));
    assert_eq!(
        strip_spans(&first),
        strip_spans(&second),
        "AST mismatch after roundtrip\nsource:\n{src}\nprinted:\n{printed}"
    );
    let once = format_source(src).unwrap();
    assert_eq!(
        once,
        format_source(&once).unwrap(),
        "formatting is not idempotent\n{once}"
    );
    printed
}

fn first_fn_tail(src: &str) -> Expr {
    let prog = parse(src).unwrap_or_else(|e| panic!("parse failed: {e:?}\n{src}"));
    match &prog.items[0] {
        Item::Fn(fd) => fd.body.tail.as_deref().expect("fn tail").clone(),
        other => panic!("expected fn item, got {other:?}"),
    }
}

fn first_filter_qexpr(src: &str) -> QExpr {
    let prog = parse(src).unwrap_or_else(|e| panic!("parse failed: {e:?}\n{src}"));
    let tail = match &prog.items[0] {
        Item::Fn(fd) => fd.body.tail.as_deref().expect("fn tail"),
        other => panic!("expected fn item, got {other:?}"),
    };
    let ExprKind::RelOp {
        op: RelOpCall::Named { name, args, .. },
        ..
    } = &tail.kind
    else {
        panic!("expected filter rel op, got {:?}", tail.kind);
    };
    assert_eq!(name.node, "filter");
    let ExprKind::QueryCallback(cb) = &args[0].kind else {
        panic!("expected query callback, got {:?}", args[0].kind);
    };
    (*cb.body).clone()
}

// ============================================================================
// Decision #1: `??` precedence
// ============================================================================

#[test]
fn coalesce_forbids_unparenthesized_mixes_in_expr_and_qexpr() {
    let cases = [
        "a ?? b == c",
        "a == b ?? c",
        "a ?? b != c",
        "a != b ?? c",
        "a ?? b < c",
        "a < b ?? c",
        "a ?? b <= c",
        "a <= b ?? c",
        "a ?? b > c",
        "a > b ?? c",
        "a ?? b >= c",
        "a >= b ?? c",
        "a ?? b && c",
        "a && b ?? c",
        "a ?? b || c",
        "a || b ?? c",
        "a in xs ?? false",
        "a ?? b in xs",
        "a in [1, 2] ?? false",
        "a == b && c ?? d",
        "a == b || c ?? d",
        "a ?? b ?? c == d",
    ];
    for expr in cases {
        let script_src = format!("fn f() {{ {expr} }}");
        parse_fails(&script_src, "parentheses");
        let query_src = format!("fn f() {{ t.filter(\\r -> {expr}) }}");
        parse_fails(&query_src, "parentheses");
    }
}

#[test]
fn coalesce_allows_valid_expressions_and_associates_right() {
    let allowed = [
        "a ?? b ?? c",
        "a + b ?? 0",
        "0 ?? a + b",
        "a * b ?? 0",
        "!a ?? false",
        "-a ?? 0",
        "(a ?? b) == c",
        "a == (b ?? c)",
        "(a ?? b) && c",
        "a && (b ?? c)",
        "(a ?? b) || c",
        "a || (b ?? c)",
        "(a ?? b) in xs",
        "(a in xs) ?? false",
        "(a ?? 0) + 1",
        "((a ?? b)) == c",
    ];
    for expr in allowed {
        let script_src = format!("fn f() {{ {expr} }}");
        assert!(
            parse(&script_src).is_ok(),
            "script expr should parse: {expr}"
        );
        let query_src = format!("fn f() {{ t.filter(\\r -> {expr}) }}");
        assert!(parse(&query_src).is_ok(), "qexpr should parse: {expr}");
    }

    let script_chain = first_fn_tail("fn f() { a ?? b ?? c }");
    match &script_chain.kind {
        ExprKind::Binary {
            op: BinOp::Coalesce,
            left,
            right,
        } => {
            assert!(matches!(left.kind, ExprKind::Path(_)));
            assert!(matches!(
                right.kind,
                ExprKind::Binary {
                    op: BinOp::Coalesce,
                    ..
                }
            ));
        }
        other => panic!("expected right-assoc Coalesce, got {other:?}"),
    }

    let query_chain = first_filter_qexpr("fn f() { t.filter(\\r -> a ?? b ?? c) }");
    match &query_chain.kind {
        QExprKind::Binary {
            op: BinOp::Coalesce,
            left,
            right,
        } => {
            assert!(matches!(left.kind, QExprKind::Ident(_)));
            assert!(matches!(
                right.kind,
                QExprKind::Binary {
                    op: BinOp::Coalesce,
                    ..
                }
            ));
        }
        other => panic!("expected right-assoc QExpr Coalesce, got {other:?}"),
    }

    let script_add = first_fn_tail("fn f() { a + b ?? 0 }");
    match &script_add.kind {
        ExprKind::Binary {
            op: BinOp::Coalesce,
            left,
            ..
        } => {
            assert!(matches!(
                left.kind,
                ExprKind::Binary { op: BinOp::Add, .. }
            ));
        }
        other => panic!("expected (a + b) ?? 0, got {other:?}"),
    }

    let query_add = first_filter_qexpr("fn f() { t.filter(\\r -> 0 ?? a + b) }");
    match &query_add.kind {
        QExprKind::Binary {
            op: BinOp::Coalesce,
            right,
            ..
        } => {
            assert!(matches!(
                right.kind,
                QExprKind::Binary { op: BinOp::Add, .. }
            ));
        }
        other => panic!("expected 0 ?? (a + b), got {other:?}"),
    }
}

#[test]
fn coalesce_pretty_roundtrips_in_expr_and_qexpr() {
    let cases = [
        "(a ?? b) ?? c",
        "a ?? b ?? c",
        "(a ?? b) == c",
        "a == (b ?? c)",
        "(a ?? b) != c",
        "(a ?? b) < c",
        "(a ?? b) && c",
        "a && (b ?? c)",
        "(a ?? b) || c",
        "a || (b ?? c)",
        "(a ?? b) in xs",
        "(a in xs) ?? false",
        "(a in [1, 2]) ?? false",
        "a + b ?? 0",
        "0 ?? a + b",
        "(a ?? 0) + 1",
    ];
    for expr in cases {
        let script_printed = roundtrip(&format!("fn f() {{ {expr} }}"));
        assert!(
            parse(&script_printed).is_ok(),
            "script printed failed reparse: {script_printed}"
        );
        let query_printed = roundtrip(&format!("fn f() {{ t.filter(\\r -> {expr}) }}"));
        assert!(
            parse(&query_printed).is_ok(),
            "query printed failed reparse: {query_printed}"
        );
    }
}

// ============================================================================
// Decision #2: Raw identifiers `r#ident`
// ============================================================================

#[test]
fn raw_ident_covers_all_reserved_keywords() {
    assert_eq!(ALL_RESERVED_KEYWORDS.len(), 26);
    for kw in ALL_RESERVED_KEYWORDS {
        assert!(
            TokenKind::keyword(kw).is_some(),
            "{kw} should be a reserved keyword"
        );
        let raw = format!("r#{kw}");
        let toks = lexer::lex(&raw).unwrap_or_else(|e| panic!("lex {raw} failed: {e:?}"));
        assert_eq!(toks[0].kind, TokenKind::Ident((*kw).to_string()));

        let src = format!("fn f() -> int {{ let r#{kw} = 1; r#{kw} }}");
        ok(&src);
    }
}

#[test]
fn raw_ident_all_contexts_and_non_keyword_equivalence() {
    let src = r#"
import schema::r#type;

struct S {
    r#type: string,
}

fn non_kw_equiv() -> int {
    let r#foo = 10;
    let bar = 20;
    foo + r#bar
}

query q(e: S) {
    let r#type = e.r#type;
    schema::r#type
        .sort(:r#type)
        .map(\r -> { r#type: r.r#type, r#in: r.r#in, label: r#type })
}

modify ins(r#type: string, r#in: int) {
    schema::r#type
        .insert({ id: 1, r#type, r#in })
        .on_conflict(:r#type)
}

suite s {
    db d {
        r#type {
            { id: 1, r#type: "x", r#in: 2 }
        }
    }

    test t() {
        let r#type = "y";
        let r#in = 3;
        seed r#type {
            { id: 2, r#type, r#in }
        };
        let rec = { r#type: "x" };
        let short = { r#type, };
        let s1 = S { r#type: "x" };
        let s2 = S { r#type };
        assert(rec.r#type == s1.r#type);
        assert(short.r#type == s2.r#type);
    }
}
"#;
    let out = ok(src);
    let tbl = out
        .module
        .referenced_schema
        .get("type")
        .expect("referenced_schema should record unescaped `type` table");
    assert!(tbl.columns.contains_key("type"));
    assert!(tbl.columns.contains_key("in"));
    assert!(tbl.columns.contains_key("id"));
    assert!(out.module.referenced_schema.get("r#type").is_none());

    suite_ok(src);

    let q_shorthand = r#"
import schema::r#type;
query q(r#type: string) {
    schema::r#type.map(\_ -> { r#type })
}
"#;
    ok(q_shorthand);
}

#[test]
fn raw_ident_lexer_rejects_malformed_inputs() {
    lex_fails("r#", "expected identifier after `r#`");
    lex_fails("r# ", "expected identifier after `r#`");
    lex_fails("r#123", "expected identifier after `r#`");
    lex_fails("r##", "expected identifier after `r#`");
    lex_fails("r# foo", "expected identifier after `r#`");
    lex_fails("r#_", "cannot be a raw identifier");
}

#[test]
fn raw_ident_pretty_roundtrips_and_avoids_spurious_prefixes() {
    let src = r#"
import schema::r#type;
import schema::users;

struct S {
    r#type: string,
}

fn r#fn(r#schema: string) -> string {
    let r#foo = r#schema;
    let r#type = foo;
    let _ = S { r#type };
    r#type
}

query q() {
    schema::r#type.sort(:r#type).map(\r -> { r#type: r.r#type })
}

query q_short(r#type: string) {
    schema::r#type.map(\_ -> { r#type })
}

query q_users() {
    schema::users.map(\u -> { id: u.id })
}

modify m() -> mod int {
    mod::noop
}

suite s {
    db d {
        r#type {
            { id: 1, r#type: "x", r#in: 2 }
        }
    }
}
"#;
    let printed = roundtrip(src);
    assert!(printed.contains("import schema::r#type;"), "{printed}");
    assert!(printed.contains("fn r#fn(r#schema: string)"), "{printed}");
    assert!(printed.contains(":r#type"), "{printed}");
    assert!(printed.contains("{r#type}"), "{printed}");
    assert!(printed.contains("schema::r#type"), "{printed}");
    assert!(printed.contains("schema::users"), "{printed}");
    assert!(printed.contains("mod::noop"), "{printed}");
    assert!(!printed.contains("r#foo"), "should not emit r#foo:\n{printed}");
    assert!(
        !printed.contains("r#schema::"),
        "should not escape schema path prefix:\n{printed}"
    );
    assert!(
        !printed.contains("r#mod::"),
        "should not escape mod::noop:\n{printed}"
    );
}

// ============================================================================
// Decision #3: Structural `==` / `!=` on script composites (compile-time)
// ============================================================================

#[test]
fn structural_eq_positive_types_and_outer_maybe_lifting() {
    ok(r#"
struct S { x: int, y: Maybe<int> }
struct Box<T> { v: T }
enum Opt<T> { None, Some(T) }
enum Shape {
    Unit,
    Pair(int, string),
    Named { a: int, b: Maybe<string> },
}
enum IntList { Nil, Cons(int, IntList) }
struct Node { v: int, next: Maybe<Node> }

fn check_all(s1: S, s2: S, ms1: Maybe<S>, ms2: Maybe<S>, l1: IntList, l2: IntList, n1: Node, n2: Node) -> bool {
    let u = (() == ()) && !(() != ());
    let t = (1, "a") == (1, "a") && ((unknown : Maybe<int>), 1) == (unknown, 1);
    let ls = [1, 2] == [1, 2] && [(unknown : Maybe<int>)] == [unknown] && [[1]] == [[1]];
    let st = if s1 == s2 { s1 != s2 } else { Box { v: 1 } == Box { v: 1 } };
    let en = Shape::Unit == Shape::Pair(1, "x")
        || Shape::Named { a: 1, b: unknown } == Shape::Named { a: 1, b: unknown }
        || Opt::Some(1) == Opt::None;
    let rec = l1 == l2 && n1 == n2;
    let deferred_list = { let x = []; x == [1] };
    let deferred_maybe: Maybe<bool> = { let m = unknown; m == S { x: 1, y: unknown } };
    let lifted1: Maybe<bool> = ms1 == s1;
    let lifted2: Maybe<bool> = s1 == ms2;
    let lifted3: Maybe<bool> = ms1 != ms2;
    u && t && ls && st && en && rec && deferred_list
        && (deferred_maybe ?? true)
        && (lifted1 ?? true)
        && (lifted2 ?? true)
        && (lifted3 ?? true)
}

fn check_ptr() -> bool {
    var a = 1;
    var b = 1;
    let pa = &a;
    let pb = &b;
    pa == pa && pa != pb
}
"#);

    fails(
        r#"
struct S { x: int }
fn bad(ms: Maybe<S>, s: S) -> int {
    if ms == s { 1 } else { 2 }
}
"#,
        "Maybe<bool>",
    );

    suite_ok(r#"
import schema::single;
query get_one() { single.map(\r -> { id: r.id }).one() }
suite s {
    test t() {
        let row = get_one();
        let exp1 = { id: 1 };
        let exp2 = { id: 2 };
        assert(row == exp1);
        assert(row != exp2);
    }
}
"#);
}

#[test]
fn structural_eq_rejects_non_equatable_types_top_level_and_nested() {
    let header = r#"
import schema::users;
struct Wrap<T> { inner: T }
enum EWrap<T> { Val(T) }
enum EStruct<T> { Val { item: T } }
fn helper() -> int { 1 }
"#;

    let bad_rel = [
        ("fn f() -> bool { users == users }", "rel"),
        ("fn f() -> bool { Wrap { inner: users } == Wrap { inner: users } }", "field `inner`"),
        ("fn f() -> bool { EWrap::Val(users) == EWrap::Val(users) }", "variant `Val`"),
        ("fn f() -> bool { EStruct::Val { item: users } == EStruct::Val { item: users } }", "variant `Val` field `item`"),
        ("fn f() -> bool { (1, users) == (1, users) }", "tuple element `1`"),
        ("fn f() -> bool { [users] == [users] }", "list element"),
        ("fn f(a: Maybe<typeof(users)>) -> Maybe<bool> { a == a }", "does not support equality"),
    ];
    for (body, needle) in bad_rel {
        fails(&format!("{header}\n{body}"), needle);
    }

    fails(
        &format!("{header}\nfn f() -> bool {{ users.first() == users.first() }}"),
        "does not support equality",
    );
    fails(
        &format!("{header}\nfn f() -> bool {{ Wrap {{ inner: users.first() }} == Wrap {{ inner: users.first() }} }}"),
        "field `inner`",
    );
    fails(
        &format!("{header}\nfn f() -> bool {{ users.one() == users.one() }}"),
        "does not support equality",
    );
    fails(
        &format!("{header}\nfn f() -> bool {{ users.filter(\\r -> r.id == 1).delete() == users.filter(\\r -> r.id == 1).delete() }}"),
        "does not support equality",
    );
    fails(
        &format!("{header}\nfn f(a: fn() -> int, b: fn() -> int) -> bool {{ a == b }}"),
        "does not support equality",
    );
    fails(
        &format!("{header}\nfn f(a: fn() -> int) -> bool {{ Wrap {{ inner: a }} == Wrap {{ inner: a }} }}"),
        "field `inner`",
    );
    fails(
        &format!("{header}\nfn f() -> bool {{ let p = \\r: {{ id: int }} -> r.id == 1; p == p }}"),
        "does not support equality",
    );
    fails(
        &format!("{header}\nfn f() -> bool {{ let p = \\r: {{ id: int }} -> r.id == 1; (p,) == (p,) }}"),
        "tuple element `0`",
    );

    fails(
        r#"
import schema::users;
enum BadList { Nil, Cons(typeof(users), BadList) }
fn f(a: BadList, b: BadList) -> bool { a == b }
"#,
        "does not support equality",
    );
    fails(
        r#"
import schema::users;
struct BadNode { r: typeof(users), next: List<BadNode> }
fn f(a: BadNode, b: BadNode) -> bool { a == b }
"#,
        "field `r`",
    );
    fails(
        "import schema::users;\nfn f() -> bool { users != users }",
        "does not support equality",
    );

    fails(
        "fn f(a: json, b: json) -> bool { a == b }",
        "does not support equality",
    );
    fails(
        "fn f(a: Maybe<json>, b: Maybe<json>) -> Maybe<bool> { a == b }",
        "does not support equality",
    );
    fails(
        "struct J { j: json }\nfn f(a: J, b: J) -> bool { a == b }",
        "field `j`",
    );
    fails(
        "fn f(a: List<json>, b: List<json>) -> bool { a == b }",
        "list element",
    );
    fails(
        "enum EJ { A(json) }\nfn f(a: EJ, b: EJ) -> bool { a == b }",
        "variant `A`",
    );
    fails(
        "fn f(a: (int, json), b: (int, json)) -> bool { a == b }",
        "tuple element `1`",
    );

    fails(
        "fn eq<T>(a: T, b: T) -> bool { a == b }",
        "generic type parameter",
    );
    fails(
        "fn eq<T>(a: List<T>, b: List<T>) -> bool { a == b }",
        "generic type parameter",
    );
    fails(
        "struct Box<T> { v: T }\nfn eq<T>(a: Box<T>, b: Box<T>) -> bool { a == b }",
        "generic type parameter",
    );

    fails_any(
        "struct A { x: int }\nstruct B { x: int }\nfn f(a: A, b: B) -> bool { a == b }",
    );

    fails(
        "struct S { x: int }\nimport schema::users;\nquery q(s: S) { users.filter(\\_ -> s == s) }",
        "cannot capture",
    );
    fails_any(
        "import schema::users;\nquery q() { users.filter(\\_ -> [1] == [1]) }",
    );
    fails(
        "import schema::users;\nquery q() { users.filter(\\r -> { id: r.id } == { id: r.id }) }",
        "scalar",
    );
    fails(
        "import schema::users;\nquery q() { users.filter(\\r -> { id: r.id } != { id: r.id }) }",
        "scalar",
    );
    fails_any(
        "import schema::users;\nquery q() { users.filter(\\r -> (r.id, r.name) == (r.id, r.name)) }",
    );

    fails_any("struct S { x: int }\nfn f(s: S, xs: List<S>) -> bool { s in xs }");
    fails_any("fn f(x: List<int>, xs: List<List<int>>) -> bool { x in xs }");
    fails(
        "struct S { x: int }\nfn f(a: S, b: S) -> bool { a < b }",
        "does not support ordering",
    );
    fails(
        "fn f(a: List<int>, b: List<int>) -> bool { a < b }",
        "does not support ordering",
    );
}

// ============================================================================
// Decision #5a: Single-row `returning` `.first()` / `.one()`
// ============================================================================

#[test]
fn returning_single_row_positive_interface_and_suite() {
    let src = r#"
import schema::orders;

fn take_first(m: mod First<{ id: int }>) -> mod First<{ id: int }> { m }
fn take_one(m: mod One<{ id: int }>) -> mod One<{ id: int }> { m }

modify ins_many() -> mod rel { id: int } {
    orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id })
}
modify ins_first() -> mod First<{ id: int }> {
    let m: mod First<{ id: int }> = orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).first();
    take_first(m)
}
modify ins_one() -> mod One<{ id: int }> {
    let m: mod One<{ id: int }> = orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).one();
    take_one(m)
}
modify ins_first_inferred() {
    orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).first()
}
modify ins_one_inferred() {
    orders.insert({ id: 1, amount: 10 }).returning(\r -> { id: r.id }).one()
}
modify upd_first() {
    orders.filter(\r -> r.id == 1).update(\r -> r { amount: 2 }).returning(\r -> { id: r.id }).first()
}
modify upd_one() {
    orders.filter(\r -> r.id == 1).update(\r -> r { amount: 2 }).returning(\r -> { id: r.id }).one()
}
modify del_first() {
    orders.filter(\r -> r.id == 1).delete().returning(\r -> { id: r.id }).first()
}
modify del_one() {
    orders.filter(\r -> r.id == 1).delete().returning(\r -> { id: r.id }).one()
}
modify upsert_first() {
    orders.insert({ id: 1, amount: 10 }).on_conflict(:id).returning(\r -> { id: r.id }).first()
}
modify upsert_one() {
    orders.insert({ id: 1, amount: 10 }).on_conflict(:id, \(e, x) -> e { amount: x.amount }).returning(\r -> { id: r.id }).one()
}

suite s {
    test materialize() {
        let rf: Maybe<{ id: int }> = ins_first();
        let ro: { id: int } = ins_one();
        let _ = ro.id;
        assert(is_unknown(rf) || !is_unknown(rf));
    }
}
"#;
    let out = ok(src);
    let card_of = |name: &str| {
        let m = out
            .interface
            .modifications
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("missing modify {name}"));
        match &m.returns {
            InterfaceModReturn::Rows { cardinality, .. } => *cardinality,
            other => panic!("expected Rows for {name}, got {other:?}"),
        }
    };
    assert_eq!(card_of("ins_many"), RowCardinality::Many);
    assert_eq!(card_of("ins_first"), RowCardinality::Optional);
    assert_eq!(card_of("ins_one"), RowCardinality::One);
    assert_eq!(card_of("ins_first_inferred"), RowCardinality::Optional);
    assert_eq!(card_of("ins_one_inferred"), RowCardinality::One);
    assert_eq!(card_of("upd_first"), RowCardinality::Optional);
    assert_eq!(card_of("upd_one"), RowCardinality::One);
    assert_eq!(card_of("del_first"), RowCardinality::Optional);
    assert_eq!(card_of("del_one"), RowCardinality::One);
    assert_eq!(card_of("upsert_first"), RowCardinality::Optional);
    assert_eq!(card_of("upsert_one"), RowCardinality::One);

    suite_ok(src);

    suite_fails(
        r#"
import schema::orders;
modify m_first() { orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).first() }
suite s {
    test bad() {
        let _ = m_first().id;
    }
}
"#,
        "Maybe",
    );
}

#[test]
fn returning_single_row_rejections() {
    let base_ins = "orders.insert({ id: 1, amount: 1 })";
    let base_first = "orders.insert({ id: 1, amount: 1 }).returning(\\r -> { id: r.id }).first()";
    let base_one = "orders.insert({ id: 1, amount: 1 }).returning(\\r -> { id: r.id }).one()";

    fails(
        &format!("import schema::orders;\nmodify m() {{ {base_ins}.first() }}"),
        "requires `.returning(...)`",
    );
    fails(
        &format!("import schema::orders;\nmodify m() {{ {base_ins}.one() }}"),
        "requires `.returning(...)`",
    );

    for (label, base) in [("first", base_first), ("one", base_one)] {
        fails(
            &format!("import schema::orders;\nmodify m() {{ {base}.first() }}"),
            "already a single-row modification",
        );
        fails(
            &format!("import schema::orders;\nmodify m() {{ {base}.one() }}"),
            "already a single-row modification",
        );
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.returning(\\r -> {{ id: r.id }}) }}"
        ));
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.on_conflict(:id) }}"
        ));
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.lock_for_update() }}"
        ));
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.lock_for_share() }}"
        ));
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.filter(\\_ -> true) }}"
        ));
        fails_any(&format!(
            "import schema::orders;\nmodify m() {{ {base}.map(\\r -> {{ id: r.id }}) }}"
        ));
        let _ = label;
    }

    fails_any("query q() -> mod First<{ id: int }> { mod::noop }");
    fails_any("import schema::orders;\nquery q() -> mod One<{ id: int }> { orders.insert({ id: 1, amount: 1 }).returning(\\r -> { id: r.id }).one() }");
    fails_any("import schema::orders;\nquery q(m: mod First<{ id: int }>) { orders }");
    fails_any("import schema::orders;\nquery q(m: mod One<{ id: int }>) { orders }");
    fails_any("modify m(x: mod First<{ id: int }>) -> mod int { mod::noop }");
    fails_any("modify m(x: mod One<{ id: int }>) -> mod int { mod::noop }");
}

// ============================================================================
// Decision #5b: Polymorphic `mod::noop`
// ============================================================================

#[test]
fn mod_noop_parse_pretty_and_syntax_rejections() {
    let printed = roundtrip("modify m() -> mod int { mod::noop }");
    assert!(printed.contains("mod::noop"), "{printed}");

    parse_fails("fn f() { mod }", "::noop");
    parse_fails("fn f() { mod:: }", "::noop");
    parse_fails("fn f() { mod::foo }", "::noop");
    parse_fails("fn f() { mod {} }", "::noop");
    fails(
        "modify m() -> mod int { mod::noop() }",
        "not a function",
    );
    parse_fails(
        "fn f() { t.filter(\\_ -> mod::noop) }",
        "expected",
    );
}

#[test]
fn mod_noop_polymorphism_and_empty_referenced_schema() {
    let noop_only = ok(r#"
modify m_int() -> mod int { mod::noop }
modify m_rel() -> mod rel { id: int } { mod::noop }
modify m_first() -> mod First<{ id: int }> { mod::noop }
"#);
    assert!(
        noop_only.module.referenced_schema.tables.is_empty(),
        "expected empty referenced_schema, got {:?}",
        noop_only.module.referenced_schema.tables
    );

    ok(r#"
import schema::orders;

fn id_int(m: mod int) -> mod int { m }
fn id_rel(m: mod rel { id: int }) -> mod rel { id: int } { m }
fn id_first(m: mod First<{ id: int }>) -> mod First<{ id: int }> { m }

modify let_and_asc() -> mod int {
    let a: mod int = mod::noop;
    let _b = (mod::noop : mod rel { id: int });
    let _c = (mod::noop : mod First<{ id: int }>);
    let _d = id_rel(mod::noop);
    let _e = id_first(mod::noop);
    id_int(a)
}

modify if_both_orders_int(c: bool) -> mod int {
    if c {
        orders.insert({ id: 1, amount: 1 })
    } else {
        mod::noop
    }
}

modify if_both_orders_int_rev(c: bool) -> mod int {
    if c {
        mod::noop
    } else {
        orders.insert({ id: 1, amount: 1 })
    }
}

modify if_rel_fwd(c: bool) -> mod rel { id: int } {
    if c {
        orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id })
    } else {
        mod::noop
    }
}

modify if_rel_rev(c: bool) -> mod rel { id: int } {
    if c {
        mod::noop
    } else {
        orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id })
    }
}

modify if_first_fwd(c: bool) -> mod First<{ id: int }> {
    if c {
        orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).first()
    } else {
        mod::noop
    }
}

modify if_first_rev(c: bool) -> mod First<{ id: int }> {
    if c {
        mod::noop
    } else {
        orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).first()
    }
}

modify match_both_orders(n: int) -> mod First<{ id: int }> {
    match n {
        0 => mod::noop,
        _ => orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).first(),
    }
}

modify match_rev(n: int) -> mod int {
    match n {
        0 => orders.insert({ id: 1, amount: 1 }),
        _ => mod::noop,
    }
}

modify let_then_if(c: bool) -> mod int {
    let m = mod::noop;
    if c { orders.insert({ id: 1, amount: 1 }) } else { m }
}

modify branch_then_first(c: bool) -> mod First<{ id: int }> {
    (if c {
        orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id })
    } else {
        mod::noop
    }).first()
}
"#);
}

#[test]
fn mod_noop_rejections() {
    fails(
        "modify m() -> mod One<{ id: int }> { mod::noop }",
        "0 rows",
    );
    fails(
        "import schema::orders;\nmodify m(c: bool) -> mod One<{ id: int }> { if c { orders.insert({ id: 1, amount: 1 }).returning(\\r -> { id: r.id }).one() } else { mod::noop } }",
        "0 rows",
    );
    fails(
        "import schema::orders;\nmodify m(c: bool) -> mod One<{ id: int }> { match c { true => mod::noop, false => orders.insert({ id: 1, amount: 1 }).returning(\\r -> { id: r.id }).one(), } }",
        "0 rows",
    );
    fails(
        "modify m() -> mod int { let _x: mod One<{ id: int }> = mod::noop; mod::noop }",
        "0 rows",
    );
    fails(
        "modify m() -> mod int { let _x = (mod::noop : mod One<{ id: int }>); mod::noop }",
        "0 rows",
    );
    fails(
        "fn take(x: mod One<{ id: int }>) -> mod One<{ id: int }> { x }\nmodify m() -> mod One<{ id: int }> { take(mod::noop) }",
        "0 rows",
    );

    fails(
        "modify m() { mod::noop.returning(\\r -> { id: r.id }) }",
        "cannot call `.returning(...)` on `mod::noop`",
    );
    fails(
        "modify m() { mod::noop.on_conflict(:id) }",
        "cannot call `.on_conflict(...)` on `mod::noop`",
    );
    fails(
        "import schema::orders;\nmodify m(c: bool) { (if c { orders.insert({ id: 1, amount: 1 }) } else { mod::noop }).returning(\\r -> { id: r.id }) }",
        "target table is not uniquely known",
    );
    fails_any(
        "import schema::orders;\nmodify m(c: bool) { (if c { orders.insert({ id: 1, amount: 1 }) } else { mod::noop }).on_conflict(:id) }",
    );
    fails("modify m() { mod::noop }", "cannot infer type of `mod::noop`");
    fails(
        "modify m() -> mod int { let _m = mod::noop; mod::noop }",
        "cannot infer type of `mod::noop`",
    );
    fails(
        "fn take<T>(x: mod T) -> mod T { x }\nfn bad<T>() -> mod T { take(mod::noop) }",
        "mod::noop",
    );
}

// ============================================================================
// Decision #6a: `table.insert(struct_value)`
// ============================================================================

#[test]
fn insert_struct_positive_and_referenced_schema() {
    let out = ok(r#"
import schema::accounts;

struct NewAccount {
    id: int,
    email: string,
}

struct NewAccountWithNick {
    id: int,
    email: string,
    nickname: string,
}

struct GenericRow<T> {
    id: T,
    email: string,
}

modify ins_plain(a: NewAccount) {
    accounts.insert(a)
}

modify ins_widen(a: NewAccountWithNick) {
    accounts.insert(a).on_conflict(:email, \(e, x) -> e { nickname: x.nickname }).returning(\r -> { id: r.id })
}

modify ins_generic(a: GenericRow<int>) -> mod First<{ id: int }> {
    accounts.insert(a).returning(\r -> { id: r.id }).first()
}

modify ins_one(a: NewAccount) -> mod One<{ id: int }> {
    accounts.insert(a).returning(\r -> { id: r.id }).one()
}
"#);
    let tbl = out.module.referenced_schema.get("accounts").unwrap();
    assert!(tbl.columns.contains_key("id"));
    assert!(tbl.columns.contains_key("email"));
    assert!(tbl.columns.contains_key("nickname"));
}

#[test]
fn insert_struct_rejections() {
    fails(
        "import schema::accounts;\nstruct Empty {}\nmodify m(e: Empty) { accounts.insert(e) }",
        "empty",
    );
    fails(
        "import schema::accounts;\nstruct Bad { id: int, email: string, nope: int }\nmodify m(b: Bad) { accounts.insert(b) }",
        "unknown column `nope`",
    );
    fails(
        "import schema::accounts;\nstruct Gen { id: int, email: string, display: string }\nmodify m(g: Gen) { accounts.insert(g) }",
        "generated",
    );
    fails_any(
        "import schema::accounts;\nstruct Wrong { id: string, email: string }\nmodify m(w: Wrong) { accounts.insert(w) }",
    );
    fails(
        "import schema::accounts;\nstruct Missing { id: int }\nmodify m(x: Missing) { accounts.insert(x) }",
        "email",
    );
    fails(
        "import schema::accounts;\nstruct NewAccount { id: int, email: string }\nmodify m(a: Maybe<NewAccount>) { accounts.insert(a) }",
        "expects a record literal, `struct`",
    );
    fails_any(
        "import schema::accounts;\nstruct NewAccount { id: int, email: string }\nmodify m(a: NewAccount) { accounts.filter(\\r -> r.id > 0).insert(a) }",
    );
}

// ============================================================================
// Decision #6b: Bare identifier shorthand `{ id, amount }`
// ============================================================================

#[test]
fn record_bare_shorthand_positive_and_block_disambiguation() {
    let src = r#"
import schema::orders;
import schema::single;
import schema::users;

modify ins_pair(id: int, amount: int) {
    orders.insert({ id, amount }).returning(\_ -> { id })
}

modify ins_single(id: int) {
    single.insert({ id })
}

query q_map(id: int) {
    users.map(\r -> { id, r.name })
}

query q_mixed(id: int) {
    users.map(\r -> { id, name: "x", r.age })
}

fn single_ident_stays_block(id: int) -> int {
    let v = { id };
    v
}

query get_one_order() { orders.map(\r -> { id: r.id, amount: r.amount, note: r.note }).one() }
query get_one_single() { single.map(\r -> { id: r.id }).one() }

suite s {
    test t() {
        let id = 1;
        let amount = 50;
        let note: Maybe<string> = unknown;
        seed orders { { id, amount } };
        seed single { { id } };
        let o = get_one_order();
        assert_eq(o, { id, amount, note });
        let sg = get_one_single();
        assert_eq(sg, { id, });
    }
}
"#;
    ok(src);
    suite_ok(src);

    let prog = parse("fn f(id: int) { let v = { id }; v }").unwrap();
    let Item::Fn(fd) = &prog.items[0] else {
        panic!("expected fn");
    };
    let Stmt::Let { value, .. } = &fd.body.stmts[0] else {
        panic!("expected let");
    };
    assert!(
        matches!(value.kind, ExprKind::Block(_)),
        "expected `{{ id }}` to parse as Block, got {:?}",
        value.kind
    );

    let db_src = r#"
import schema::orders;
fn id() -> int { 1 }
suite s {
    db d {
        orders { { id, amount } }
    }
}
"#;
    assert!(parse(db_src).is_ok(), "db row shorthand should parse");

    let rt_src = r#"
import schema::orders;
import schema::users;

modify ins(id: int, amount: int) {
    orders.insert({ id, amount }).returning(\_ -> { id })
}

query q(id: int) {
    users.map(\r -> { id, name: "x", r.age })
}

fn f(id: int) -> int {
    { id }
}

suite s {
    db d {
        orders { { id, amount } }
    }

    test t() {
        let id = 1;
        let amount = 2;
        seed orders { { id, amount } };
        assert_eq(x, { id, });
        assert_eq(y, { id, amount });
    }
}
"#;
    let printed = roundtrip(rt_src);
    assert!(printed.contains("{ id, }"), "expected trailing comma in single-field script record literal:\n{printed}");
    assert!(printed.contains("{ id, amount }"), "{printed}");
}

#[test]
fn record_bare_shorthand_rejections() {
    fails(
        "import schema::orders;\nmodify m(id: int) { orders.insert({ id, id }) }",
        "duplicate column `id`",
    );
    fails(
        "import schema::orders;\nmodify m(id: int) { orders.insert({ id, id: 1 }) }",
        "duplicate column `id`",
    );
    fails(
        "import schema::users;\nquery q(id: int) { users.map(\\r -> { id, r.id }) }",
        "duplicate field `id`",
    );
    fails(
        "import schema::single;\nmodify m() { single.insert({ nope }) }",
        "nope",
    );
    fails(
        "import schema::users;\nquery q() { users.map(\\_ -> { nope }) }",
        "nope",
    );
}

// ============================================================================
// Decision #7: `rowof(expr)`
// ============================================================================

#[test]
fn rowof_positive_contextual_keyword_and_pretty_roundtrip() {
    let src = r#"
import schema::users;
import schema::orders;

type U = rowof(users);
type UQual = rowof(schema::users);
type UFirst = rowof(users.first());
type UOne = rowof(users.one());
type MRel = rowof(orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }));
type MFirst = rowof(orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).first());
type MOne = rowof(orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).one());
type PublicUser = rowof(users) { -password_hash };

fn f_row(u: rowof(users)) -> int { u.id }

query public_users() -> rel rowof(users) { -password_hash } {
    users.map(\u: rowof(users) -> { id: u.id, name: u.name, age: u.age, meta: u.meta })
}

query one_user() { users.map(\u -> { id: u.id, name: u.name, password_hash: u.password_hash, age: u.age, meta: u.meta }).one() }
query first_user() { users.map(\u -> { id: u.id, name: u.name, password_hash: u.password_hash, age: u.age, meta: u.meta }).first() }
modify ins_one() { orders.insert({ id: 1, amount: 1 }).returning(\r -> { id: r.id }).one() }

suite s {
    test t() {
        let u: rowof(users) = one_user();
        let u_alias: U = u;
        let u2: UQual = u_alias;
        let uf: Maybe<UFirst> = first_user();
        let uo: UOne = u2;
        let mo: MOne = ins_one();
        let mr: MRel = mo;
        let mf: MFirst = mo;
        assert(f_row(uo) == u.id);
        assert((mr.id == mf.id && mo.id == 1) || is_unknown(uf));
    }
}
"#;
    ok(src);
    suite_ok(src);

    let contextual = r#"
import schema::items;

type rowof_alias = int;
struct rowof {
    rowof: int,
}

fn use_rowof(rowof: int) -> rowof {
    rowof { rowof }
}

query q_col() {
    items.map(\r -> { rowof: r.rowof })
}
"#;
    ok(contextual);

    ok(r#"
type rowof = int;
fn rowof_user(x: rowof) -> int { x }
"#);

    ok(r#"
fn rowof(x: int) -> int { x + 1 }
fn caller() -> int { rowof(1) }
"#);

    let printed = roundtrip(r#"
import schema::users;
type U = rowof(users);
query q() -> rel rowof(users) { -password_hash } {
    users.map(\u: rowof(users) -> { id: u.id })
}
"#);
    assert!(printed.contains("rowof(users)"), "{printed}");
    assert!(printed.contains("rel rowof(users) {-password_hash}") || printed.contains("rel rowof(users) { -password_hash }"), "{printed}");
}

#[test]
fn rowof_rejections() {
    fails(
        "type Bad = rowof(1);",
        "`rowof(...)` expects",
    );
    fails(
        "import schema::users;\ntype Bad = rowof(users.filter(\\_ -> true).delete());",
        "`rowof(...)` expects",
    );
    fails(
        "import schema::single;\ntype Bad = rowof(single.insert({ id: 1 }));",
        "`rowof(...)` expects",
    );
    fails(
        "type Bad = rowof([1, 2]);",
        "`rowof(...)` expects",
    );
    fails(
        "type Bad = rowof(mod::noop);",
        "rowof",
    );
}

// ============================================================================
// Decision #8: Extracted join predicates diagnostic
// ============================================================================

#[test]
fn extracted_join_predicate_diagnostic_and_valid_forms() {
    for join_op in ["inner_join", "left_join"] {
        let src = format!(
            r#"
import schema::users;
import schema::orders;
query q() {{
    let p = \(l, r) -> l.id == r.id;
    users.{join_op}(orders, p)
}}
"#
        );
        let res = compile(&src, &catalog(), &MockDialect);
        let msg = render(&res);
        assert!(res.is_err(), "expected error for {join_op}");
        assert!(
            msg.contains("duplicate field `id`"),
            "expected duplicate field `id` for {join_op}, got:\n{msg}"
        );
        assert!(
            msg.contains("inline `\\(l, r) -> ...`"),
            "expected inline predicate hint for {join_op}, got:\n{msg}"
        );
        assert!(
            msg.contains("3rd projection callback"),
            "expected 3rd projection callback suggestion for {join_op}, got:\n{msg}"
        );
        assert!(
            !msg.contains("r1.id == r2.id"),
            "should not suggest r1.id == r2.id, got:\n{msg}"
        );
    }

    let inline_overlap = r#"
import schema::users;
import schema::profiles;
query q() {
    users.inner_join(profiles, \(l, r) -> l.id == r.id)
}
"#;
    let res = compile(inline_overlap, &catalog(), &MockDialect);
    let msg = render(&res);
    assert!(res.is_err(), "expected duplicate `name` error");
    assert!(msg.contains("name"), "expected mention of `name`, got:\n{msg}");
    assert!(
        !msg.contains("only applies to inline"),
        "inline predicate should keep existing diagnostic, got:\n{msg}"
    );

    ok(r#"
import schema::users;
import schema::profiles;
query q() {
    let p = \(l, r) -> l.id == r.id;
    users.inner_join(profiles, p, \(l, r) -> { id: l.id, bio: r.bio })
}
"#);

    fails_any(r#"
import schema::users;
import schema::profiles;
query q() {
    users.inner_join(profiles, :id)
}
"#);
}

#[test]
fn ascribed_mod_noop_one_rejected_and_first_allowed() {
    fails(
        "modify m() -> mod One<{ id: int }> { (mod::noop : mod rel { id: int }).one() }",
        "cannot call `.one()` on `mod::noop` because a no-op always yields 0 rows",
    );
    fails(
        "modify m() { (mod::noop : mod rel { id: int }).one() }",
        "cannot call `.one()` on `mod::noop` because a no-op always yields 0 rows",
    );
    let out = ok(
        "modify m() -> mod First<{ id: int }> { (mod::noop : mod rel { id: int }).first() }",
    );
    assert!(matches!(
        out.interface.modifications[0].returns,
        InterfaceModReturn::Rows {
            cardinality: RowCardinality::Optional,
            ..
        }
    ));
}

#[test]
fn insert_forward_declared_struct_inside_typeof_and_rowof_validates_columns() {
    fails(
        r#"
import schema::users;
type Bad = rowof(users.insert(LaterBad { bogus: 1 }).returning(\u -> { u.id }));
struct LaterBad { bogus: int }
"#,
        "unknown column `bogus`",
    );
    fails(
        r#"
import schema::users;
type Bad = typeof(users.insert(LaterBad { bogus: 1 }));
struct LaterBad { bogus: int }
"#,
        "unknown column `bogus`",
    );
    fails(
        r#"
import schema::users;
type Bad = typeof(fn(x: LaterBad) { users.insert(x) });
struct LaterBad { bogus: int }
"#,
        "unknown column `bogus`",
    );
    fails(
        r#"
import schema::users;
type Bad = typeof(users.insert(([] : List<LaterBad>)));
struct LaterBad { bogus: int }
"#,
        "unknown column `bogus`",
    );
}

#[test]
fn record_lit_pretty_print_preserves_operator_parens_and_omits_call_arg_parens() {
    let src = r#"
suite s {
    test t() {
        let id = 1;
        let amount = 2;
        let row = { id, amount };
        let _a = row == ({ id: 1 });
        let _b = ({ id: 1 }) == row;
        let _c = row == ({ id, });
        let _d = ({ id: 1 }).id;
        assert_eq(row, { id, amount });
    }
}
"#;
    let first = parse(src).unwrap_or_else(|e| panic!("initial parse failed: {e:?}"));
    let printed = pretty_program(&first);
    let second = parse(&printed)
        .unwrap_or_else(|e| panic!("re-parse failed for:\n{printed}\nerrors: {e:?}"));
    assert_eq!(
        strip_spans(&first),
        strip_spans(&second),
        "AST roundtrip mismatch:\n{printed}"
    );
    let reprinted = pretty_program(&second);
    assert_eq!(printed, reprinted, "pretty_program not idempotent");
    for expected in [
        "row == ({ id: 1 })",
        "({ id: 1 }) == row",
        "row == ({ id, })",
        "({ id: 1 }).id",
        "assert_eq(row, { id, amount })",
    ] {
        assert!(
            printed.contains(expected),
            "expected `{expected}` in:\n{printed}"
        );
    }
}

#[test]
fn rowof_and_typeof_mod_noop_emit_single_diagnostic() {
    let rowof_errs = compile("type T = rowof(mod::noop);", &catalog(), &MockDialect)
        .expect_err("expected rowof(mod::noop) to fail");
    assert_eq!(
        rowof_errs.len(),
        1,
        "expected exactly 1 diagnostic, got: {rowof_errs:#?}"
    );
    assert!(
        rowof_errs[0].message.contains("`rowof(...)` expects"),
        "unexpected diagnostic: {}",
        rowof_errs[0].message
    );

    let typeof_errs = compile("type T = typeof(mod::noop);", &catalog(), &MockDialect)
        .expect_err("expected typeof(mod::noop) to fail");
    assert_eq!(
        typeof_errs.len(),
        1,
        "expected exactly 1 diagnostic, got: {typeof_errs:#?}"
    );
    assert!(
        typeof_errs[0]
            .message
            .contains("cannot determine unambiguous type in `typeof(...)`"),
        "unexpected diagnostic: {}",
        typeof_errs[0].message
    );

    let branch_errs = compile(
        "type T = rowof(if true { mod::noop } else { mod::noop });",
        &catalog(),
        &MockDialect,
    )
    .expect_err("expected branched rowof(mod::noop) to fail");
    assert_eq!(
        branch_errs.len(),
        1,
        "expected exactly 1 diagnostic, got: {branch_errs:#?}"
    );
    assert!(
        branch_errs[0].message.contains("`rowof(...)` expects"),
        "unexpected diagnostic: {}",
        branch_errs[0].message
    );

    fails(
        "type T = rowof((mod::noop : mod One<{ id: int }>));",
        "cannot be used as `mod One",
    );
}

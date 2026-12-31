//! Edge-case coverage for `rpcql-compiler`: lexer, parser, modules, inference, nullability,
//! casts, windows, joins, modifications, row locking, explicit projection, referenced-schema
//! footprints, `match` exhaustiveness, suites, and pretty-printer round trips.
//!
//! Tests marked `#[ignore = "BUG: ..."]` document confirmed defects: each one asserts the
//! behavior required by `SYNTAX.md` / `SEMANTICS.md` and currently fails. `BUG (confirm spec)`
//! marks cases where the specs do not clearly settle the expected behavior.

use rpcql_compiler::infer::{InfType, TypeCtx};
use rpcql_compiler::pretty::{format_source, pretty_program, strip_spans};
use rpcql_compiler::token::TokenKind;
use rpcql_compiler::{
    CompileOutput, CompileResult, MemoryModuleLoader, NoopModuleLoader, ast, compile,
    compile_for_tests, compile_with_loader, lexer, parser,
};
use rpcql_core::{
    BinOp, Capabilities, Catalog, CompiledTestPlan, Dialect, DialectError, ExprIr, ExprIrKind,
    FnSig, InterfaceType, Literal, LocalId, MockDialect, ParamShape, RelGraph, ScalarType,
    SqlQuery, TableSchema, Type,
};
use std::collections::{BTreeMap, BTreeSet};

// ---- Helpers ----

fn table(name: &str, cols: &[(&str, Type)]) -> TableSchema {
    TableSchema::new(
        name,
        cols.iter()
            .map(|(n, t)| (n.to_string(), t.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn catalog() -> Catalog {
    let string = || Type::scalar("string");
    let mut cat = Catalog::new();
    cat.add_table(table(
        "users",
        &[
            ("id", Type::int()),
            ("user_id", Type::int()),
            ("name", string()),
            ("active", Type::bool()),
            ("age", Type::maybe(Type::int())),
            ("meta", Type::scalar("json")),
        ],
    ));
    cat.add_table(table(
        "orders",
        &[
            ("order_id", Type::int()),
            ("user_id", Type::int()),
            ("amount", Type::int()),
            ("note", Type::maybe(string())),
            ("status", string()),
        ],
    ));
    // `kv` and `kv_archive` deliberately share one row type.
    cat.add_table(table("kv", &[("k", Type::int()), ("v", string())]));
    cat.add_table(table("kv_archive", &[("k", Type::int()), ("v", string())]));
    let mut items = table(
        "items",
        &[
            ("id", Type::int()),
            ("name", string()),
            ("price", Type::int()),
            ("stock", Type::maybe(Type::int())),
            ("label", string()),
        ],
    );
    items.defaults = BTreeSet::from(["id".to_string()]);
    items.generated = BTreeSet::from(["label".to_string()]);
    cat.add_table(items);
    cat.add_table(table(
        "price_feed",
        &[
            ("item_id", Type::int()),
            ("new_price", Type::int()),
            ("source", string()),
        ],
    ));
    cat
}

fn render<T>(res: &CompileResult<T>) -> String {
    match res {
        Ok(_) => String::new(),
        Err(errs) => errs
            .iter()
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[track_caller]
fn ok(src: &str) -> CompileOutput {
    let res = compile(src, &catalog(), &MockDialect);
    let msg = render(&res);
    res.unwrap_or_else(|_| panic!("expected success, got:\n{msg}\nfor:\n{src}"))
}

#[track_caller]
fn fails(src: &str, needle: &str) {
    let res = compile(src, &catalog(), &MockDialect);
    assert!(
        res.is_err(),
        "expected error containing `{needle}` for:\n{src}"
    );
    let msg = render(&res);
    assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
}

/// Asserts rejection without pinning the diagnostic text (used where no diagnostic exists yet).
#[track_caller]
fn rejected(src: &str) {
    let parsed = parser::parse(lexer::lex(src).expect("source must lex"));
    assert!(parsed.is_ok(), "source must parse: {}", render(&parsed));
    assert!(
        compile(src, &catalog(), &MockDialect).is_err(),
        "expected a compile error for:\n{src}"
    );
}

fn modules(mods: &[(&str, &str)]) -> MemoryModuleLoader {
    mods.iter()
        .fold(MemoryModuleLoader::new(), |l, (path, src)| {
            l.with_module(path.split("::"), *src)
        })
}

#[track_caller]
fn ok_mods(entry: &str, mods: &[(&str, &str)]) -> CompileOutput {
    let res = compile_with_loader(entry, &modules(mods), &catalog(), &MockDialect);
    let msg = render(&res);
    res.unwrap_or_else(|_| panic!("expected success, got:\n{msg}"))
}

#[track_caller]
fn fails_mods(entry: &str, mods: &[(&str, &str)], needle: &str) {
    let res = compile_with_loader(entry, &modules(mods), &catalog(), &MockDialect);
    assert!(res.is_err(), "expected error containing `{needle}`");
    let msg = render(&res);
    assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
}

#[track_caller]
fn suite_ok(src: &str) -> CompiledTestPlan {
    let res = compile_for_tests(src, Vec::new(), &NoopModuleLoader, &catalog(), &MockDialect);
    let msg = render(&res);
    res.unwrap_or_else(|_| panic!("expected success, got:\n{msg}"))
}

#[track_caller]
fn suite_fails(src: &str, needle: &str) {
    let res = compile_for_tests(src, Vec::new(), &NoopModuleLoader, &catalog(), &MockDialect);
    assert!(res.is_err(), "expected error containing `{needle}`");
    let msg = render(&res);
    assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
}

fn kinds(src: &str) -> Vec<TokenKind> {
    lexer::lex(src)
        .unwrap_or_else(|e| panic!("lex failed: {e:?}"))
        .into_iter()
        .map(|t| t.kind)
        .collect()
}

#[track_caller]
fn lex_fails(src: &str, needle: &str) {
    let res = lexer::lex(src);
    assert!(res.is_err(), "expected lex error for {src:?}");
    let msg = render(&res);
    assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
}

fn parse(src: &str) -> CompileResult<ast::Program> {
    parser::parse(lexer::lex(src)?)
}

#[track_caller]
fn parse_fails(src: &str, needle: &str) {
    let res = parse(src);
    assert!(res.is_err(), "expected parse error for:\n{src}");
    let msg = render(&res);
    assert!(msg.contains(needle), "expected `{needle}`, got:\n{msg}");
}

/// parse -> pretty -> parse must preserve the AST, and formatting must be idempotent.
#[track_caller]
fn roundtrip(src: &str) {
    let first = parse(src).unwrap_or_else(|e| panic!("source must parse: {e:?}"));
    let printed = pretty_program(&first);
    let second = parse(&printed).unwrap_or_else(|e| panic!("printed must parse: {e:?}\n{printed}"));
    assert_eq!(
        strip_spans(&first),
        strip_spans(&second),
        "printed:\n{printed}"
    );
    let once = format_source(src).unwrap();
    assert_eq!(
        once,
        format_source(&once).unwrap(),
        "formatting is not idempotent"
    );
}

fn footprint(out: &CompileOutput, name: &str) -> Vec<String> {
    out.module
        .referenced_schema
        .get(name)
        .map(|t| t.columns.keys().cloned().collect())
        .unwrap_or_default()
}

/// `MockDialect` with overridable capabilities.
struct CapDialect(Capabilities);

impl Dialect for CapDialect {
    fn name(&self) -> &str {
        "capped"
    }
    fn capabilities(&self) -> Capabilities {
        self.0
    }
    fn is_scalar(&self, name: &str) -> bool {
        MockDialect.is_scalar(name)
    }
    fn is_numeric(&self, ty: &ScalarType) -> bool {
        MockDialect.is_numeric(ty)
    }
    fn is_orderable(&self, ty: &ScalarType) -> bool {
        MockDialect.is_orderable(ty)
    }
    fn is_equatable(&self, ty: &ScalarType) -> bool {
        MockDialect.is_equatable(ty)
    }
    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        from == to || to.as_str() == "string"
    }
    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        MockDialect.avg_return_type(ty)
    }
    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        MockDialect.scalar_fn_sig(name)
    }
    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError> {
        MockDialect.load_schema_ddl(ddl)
    }
    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        MockDialect.lower_to_sql(graph, shapes)
    }
}

// ---- Lexer ----

#[test]
fn lexer_numeric_literal_forms() {
    assert_eq!(kinds("1_000")[0], TokenKind::IntLit(1000));
    assert_eq!(kinds("9223372036854775807")[0], TokenKind::IntLit(i64::MAX));
    assert_eq!(kinds("2E-3")[0], TokenKind::FloatLit(0.002));
    assert_eq!(kinds("1_0.5_0e+0_1")[0], TokenKind::FloatLit(105.0));
    // A `.` not followed by a digit never joins the number.
    assert_eq!(
        kinds("1..=2")[..3],
        [
            TokenKind::IntLit(1),
            TokenKind::DotDotEq,
            TokenKind::IntLit(2)
        ]
    );
    assert_eq!(
        kinds("1.x")[..3],
        [
            TokenKind::IntLit(1),
            TokenKind::Dot,
            TokenKind::Ident("x".into())
        ]
    );
    lex_fails("9223372036854775808", "invalid integer literal");
    lex_fails("1e", "exponent");
    lex_fails("1e+", "exponent");
}

#[test]
#[ignore = "BUG: SYNTAX 2.4 requires a digit right after `e`; `1e_5` should be rejected but lexes as 1e5"]
fn lexer_rejects_underscore_leading_exponent() {
    assert!(lexer::lex("1e_5").is_err());
}

#[test]
#[ignore = "BUG: `1e999` should be rejected or round-trip, but lexes to infinity and pretty-prints as the identifier `inf`"]
fn lexer_overflowing_float_literal_does_not_corrupt_formatting() {
    let src = "fn f() { 1e999 }";
    if lexer::lex(src).is_ok() {
        roundtrip(src);
    }
}

#[test]
fn lexer_string_escapes_and_multibyte() {
    assert_eq!(
        kinds(r#""\"\\\n\r\t\0\u{1F600}é漢""#)[0],
        TokenKind::StringLit("\"\\\n\r\t\0\u{1F600}é漢".into())
    );
    lex_fails(r#""\q""#, "unknown escape");
    lex_fails(r#""\u{D800}""#, "invalid unicode escape");
    lex_fails(r#""\u{110000}""#, "invalid unicode escape");
    lex_fails(r#""\u{}""#, "invalid unicode escape");
    lex_fails(r#""\u41""#, "expected `{`");
    lex_fails(r#""\u{41"#, "unterminated unicode escape");
    lex_fails("\"abc", "unterminated string");
    lex_fails("\"abc\ndef\"", "unterminated string");
    lex_fails("\"abc\\", "unterminated escape");
}

#[test]
#[ignore = "BUG: SYNTAX 2.4 allows only HEX+ inside `\\u{...}`; `\\u{+41}` should be rejected but decodes to `A`"]
fn lexer_rejects_signed_unicode_escape() {
    assert!(lexer::lex(r#""\u{+41}""#).is_err());
}

#[test]
fn lexer_comments_are_non_nested_and_doc_comments_strip_one_space() {
    assert_eq!(kinds("/* /* */ x")[0], TokenKind::Ident("x".into()));
    // `/*/` does not close itself.
    assert_eq!(kinds("/*/ y */ x")[0], TokenKind::Ident("x".into()));
    lex_fails("/* open", "unterminated block comment");
    assert_eq!(kinds("//// plain\nx")[0], TokenKind::Ident("x".into()));
    assert_eq!(
        kinds("///  two\r\n")[0],
        TokenKind::DocComment(" two".into())
    );
    assert_eq!(kinds("///")[0], TokenKind::DocComment(String::new()));
}

#[test]
fn lexer_keywords_need_exact_match() {
    for word in [
        "iffy", "in_", "If", "_", "modx", "suites", "types", "as", "asc", "db", "is",
    ] {
        assert_eq!(kinds(word)[0], TokenKind::Ident(word.into()), "{word}");
    }
    for word in ["typeof", "suite", "unknown", "modify", "schema"] {
        assert!(!matches!(kinds(word)[0], TokenKind::Ident(_)), "{word}");
    }
}

#[test]
fn lexer_lossy_recovers_with_valid_spans() {
    let src = "é a # b ? c \"\\q\" d";
    let out = lexer::lex_lossy(src);
    assert!(out.errors.len() >= 4, "{:?}", out.errors);
    let idents: Vec<_> = out
        .tokens
        .iter()
        .filter_map(|t| match &t.kind {
            TokenKind::Ident(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(idents[..3], ["a", "b", "c"]);
    for t in &out.tokens {
        assert!(src.is_char_boundary(t.span.start) && src.is_char_boundary(t.span.end));
    }
    assert_eq!(out.tokens.last().unwrap().kind, TokenKind::Eof);
}

// ---- Parser ----

#[test]
fn contextual_keywords_are_ordinary_identifiers() {
    ok(r#"
struct Opts { as: int, asc: int, desc: int, rows: int, range: int, partition: int, sort: int }
fn seed(test: int, db: int) -> int { test + db }
query q(from: int, params: int, using: int, nowait: int) {
    let skip_locked = seed(from, params);
    let o = Opts { as: 1, asc: 2, desc: 3, rows: 4, range: 5, partition: 6, sort: 7 };
    schema::kv
        .map(\r -> { asc: r.k, desc: r.v })
        .filter(\rows -> rows.asc == o.rows + skip_locked + using + nowait)
        .sort(:asc desc, :desc asc)
}
"#);
    for kw in ["mod", "suite", "typeof", "schema", "rel"] {
        parse_fails(&format!("fn f() {{ let {kw} = 1; }}"), "expected");
    }
}

#[test]
fn comparisons_are_non_associative_in_both_phases() {
    parse_fails("fn f() { 1 < 2 < 3 }", "expected");
    parse_fails("fn f() { a == b != c }", "expected");
    parse_fails("fn f() { x in xs == true }", "expected");
    parse_fails(
        r"query q() { schema::kv.filter(\r -> r.k < 1 < 2) }",
        "expected",
    );
    parse_fails(
        r"query q() { schema::kv.filter(\r -> r.k in [1] == true) }",
        "expected",
    );
}

#[test]
fn operator_precedence_and_associativity() {
    let tail = |src: &str| {
        let p = parse(&format!("fn f() {{ {src} }}")).unwrap();
        strip_spans(&p)
    };
    assert_eq!(tail("a ?? b ?? c"), tail("a ?? (b ?? c)"));
    assert_ne!(tail("a ?? b ?? c"), tail("(a ?? b) ?? c"));
    assert_eq!(tail("a - b - c"), tail("(a - b) - c"));
    assert_eq!(
        tail("a || b && c == d + e * -f"),
        tail("a || (b && (c == (d + (e * (-f)))))")
    );
    assert_eq!(tail("!a in xs"), tail("(!a) in xs"));
    assert_eq!(tail("*p.a"), tail("*(p.a)"));
    assert_eq!(tail("a ?? b || c"), tail("a ?? (b || c)"));
}

#[test]
fn header_expressions_exclude_unparenthesized_braces() {
    ok(r#"
struct Foo { a: int }
fn get(f: Foo) -> int { f.a }
fn good(xs: List<Foo>, y: int) -> int {
    var n = 0;
    if get(Foo { a: 1 }) == y { n = 1; }
    if (Foo { a: 1 }).a == y { n = 2; }
    for f in [Foo { a: 1 }, Foo { a: 2 }] { n = n + f.a; }
    while n < (Foo { a: 9 }).a { n = n + 1; }
    match (Foo { a: 3 }) { Foo { a } => a + n }
}
"#);
    parse_fails(
        "fn f() { if x == Foo { a: 1 } { 1 } else { 2 } }",
        "expected",
    );
    // Query `if` headers parse the brace as the branch, not as a record update.
    ok(r#"query q() { schema::users.map(\u -> { x: if u.active { 1 } else { 0 } }) }"#);
}

#[test]
fn trailing_commas_everywhere() {
    ok(r#"
type Row = { a: int, b: string, };
type Pair<A, B,> = (A, B,);
struct S<T,> { x: T, }
enum E { A(int, string,), B { y: int, }, }
fn f<T,>(a: T, b: (int,),) -> int { b.0 }
query q(ids: List<int,>,) -> rel Row {
    let _s = S { x: 1, };
    let _l = [1, 2,];
    let _t: Pair<int, int,> = (1, 2,);
    let _n = f(1, (2,),);
    match E::A(1, "x",) { E::A(_, _,) => (), E::B { y: _, .., } => (), };
    schema::kv
        .filter(\r -> r.k in [1, 2,] && r.k in ids,)
        .group_by(:k, :v, \r -> { a: r.k, b: r.v, },)
        .window(partition(:a,), sort(:b desc,), rows(..=@), \r -> { r.a, r.b, },)
        .sort(:a, :b asc,)
}
"#);
}

#[test]
fn parser_rejects_empty_or_malformed_relation_clauses() {
    let q = |ops: &str| format!(r"query q() {{ schema::orders.{ops} }}");
    parse_fails(&q("sort()"), "at least one sort key");
    parse_fails(
        &q(r"group_by(\o -> { n: count() })"),
        "at least one `:field`",
    );
    parse_fails(
        &q(r"window(partition(), \o -> { n: count() })"),
        "at least one field",
    );
    parse_fails(
        &q(r"window(sort(:amount), sort(:amount), \o -> { n: count() })"),
        "duplicate",
    );
    parse_fails(
        &q(r"window(partition(:amount), partition(:amount), \o -> { n: count() })"),
        "duplicate",
    );
    parse_fails(
        &q(r"window(rows(..=@), range(..=@), \o -> { n: count() })"),
        "duplicate",
    );
    parse_fails(
        &q(r"window(groups(..=@), \o -> { n: count() })"),
        "unknown `window` clause",
    );
    parse_fails(&q("window(sort(:amount))"), "trailing query callback");
    parse_fails(&q(r"window(rows(@), \o -> { n: count() })"), "expected");
    parse_fails(&q(r"window(rows(5..=@), \o -> { n: count() })"), "expected");
    parse_fails(
        &q(r"window(rows(@-n..=@), \o -> { n: count() })"),
        "non-negative integer",
    );
    parse_fails(&q("sort(amount)"), "expected");
}

#[test]
fn parser_rejects_refutable_patterns_in_binding_positions() {
    for src in [
        "fn f() { let 1 = x; }",
        "fn f() { var a | b = x; }",
        "fn f() { for \"a\" in xs {} }",
        "fn f(true: bool) {}",
        "fn f() { let (a, unknown) = x; }",
        "fn f() { fn(-1) -> 1 }",
        "query q() { t.map(\\1 -> { a: 1 }) }",
    ] {
        parse_fails(src, "refutable pattern");
    }
}

#[test]
fn parser_requires_separators_between_match_arms_and_statements() {
    parse_fails("fn f() { match x { 1 => 2 _ => 3 } }", "expected");
    parse("fn f() { match x { 1 => { 2 } _ => { 3 } } }").unwrap();
    parse("fn f() { match x { 1 => if a { 1 } else { 2 } _ => 3 } }").unwrap();
    parse_fails("fn f() { let x = 1 let y = 2; }", "expected");
    parse_fails("fn f() { g() h() }", "expected `;`");
    parse_fails("fn f() { return 1 }", "expected");
    parse("fn f() { if a {} while b {} { } 1 }").unwrap();
}

#[test]
fn parser_recovers_and_reports_multiple_items() {
    let toks = lexer::lex_lossy(
        "struct A { x int }\nfn good() -> int { 1 }\nenum B { , }\nquery ok_q() { 1 }",
    );
    let out = parser::parse_lossy(toks.tokens);
    assert!(out.errors.len() >= 2, "{:?}", out.errors);
    let names: Vec<_> = out
        .program
        .items
        .iter()
        .filter_map(|i| match i {
            ast::Item::Fn(f) => Some(f.name.node.as_str()),
            ast::Item::Query(q) => Some(q.name.node.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["good", "ok_q"]);
}

#[test]
fn insert_brace_is_a_record_literal_and_parens_allow_blocks() {
    ok(r#"
modify copy() {
    schema::kv.insert(({
        let q = schema::kv_archive.filter(\r -> r.k > 1);
        q.map(\r -> { r.k, r.v })
    }))
}
"#);
    parse_fails(
        "modify m() { schema::kv.insert({ let q = 1; q }) }",
        "expected",
    );
}

#[test]
fn unit_and_one_tuples_are_distinct_from_grouping() {
    ok(r#"
fn one(t: (int,)) -> int { t.0 }
fn unit(u: ()) -> int { 1 }
fn g() -> int { one((1,)) + unit(()) + unit() + (2) }
fn pair(p: (int, int)) -> int { p.0 + p.1 }
fn h() -> int { let p = (1, 2); pair(p) + pair((3, 4)) }
"#);
    fails(
        "fn one(t: (int,)) -> int { t.0 }\nfn g() -> int { one(1) }",
        "type mismatch",
    );
    fails("fn f(t: (int, int)) -> int { t.2 }", "out of bounds");
}

#[test]
#[ignore = "BUG (confirm spec): the grammar allows `fn(v) -> Pair { a: v }` as a `-> expr` lambda with a struct-literal body, but it is parsed as return type + block and rejected; SYNTAX 7.3/8.6 do not say which form wins"]
fn lambda_expression_body_may_be_a_struct_literal() {
    ok(r#"
struct Pair { a: int, b: string }
fn f() -> int {
    let mk = fn(v: int) -> Pair { a: v, b: "x" };
    mk(1).a
}
"#);
}

// ---- Modules ----

#[test]
fn module_cycles_are_reported_for_self_long_and_inline_paths() {
    fails_mods("import a;", &[("a", "import a;")], "circular module import");
    fails_mods(
        "import a;",
        &[("a", "import b;"), ("b", "import c;"), ("c", "import a;")],
        "a -> b -> c -> a",
    );
    // A cycle formed only by fully qualified inline paths.
    fails_mods(
        "fn f() -> int { a::x() }",
        &[
            ("a", "fn x() -> int { b::y() }"),
            ("b", "fn y() -> int { a::x() }"),
        ],
        "circular module import",
    );
}

#[test]
fn diamond_imports_share_nominal_identity() {
    ok_mods(
        "import left;\nimport right;\nquery q() { left::take(right::make()) }",
        &[
            ("base", "struct P { x: int }"),
            ("left", "import base::P;\nfn take(p: P) -> int { p.x }"),
            ("right", "fn make() -> base::P { base::P { x: 1 } }"),
        ],
    );
    // Structurally identical structs in different modules stay distinct.
    fails_mods(
        "query q() { a::take(b::P { x: 1 }) }",
        &[
            ("a", "struct P { x: int }\nfn take(p: P) -> int { p.x }"),
            ("b", "struct P { x: int }"),
        ],
        "type mismatch",
    );
}

#[test]
fn module_aliases_symbols_and_name_collisions() {
    let lib = (
        "lib",
        "struct S { x: int }\nenum E { A, B(int) }\nfn id(x: int) -> int { x }\ntype N = Maybe<int>;",
    );
    ok_mods(
        r#"
import lib as l;
import lib::S as Alias;
import lib::E;
import lib::id as same;
import lib::N;
fn f(n: N, e: E) -> int {
    let s: l::S = Alias { x: same(1) };
    let m = match e { l::E::A => 0, lib::E::B(v) => v };
    s.x + (n ?? m)
}
"#,
        &[lib],
    );
    fails_mods("import lib::S;\nstruct S {}", &[lib], "duplicate type `S`");
    fails_mods(
        "import lib::id;\nfn id() {}",
        &[lib],
        "duplicate function `id`",
    );
    fails_mods(
        "import lib;\nimport other as lib;",
        &[lib, ("other", "")],
        "duplicate imported module",
    );
    fails_mods("import lib::nope;", &[lib], "no item named `nope`");
    fails_mods("import nope::x;", &[lib], "cannot find module");
    fails_mods("fn f() -> int { lib::nope() }", &[lib], "unknown path");
    // Aliased imports do not also bind the original module name's symbols unqualified.
    fails_mods(
        "import lib::S as T;\nfn f(s: S) {}",
        &[lib],
        "unknown type `S`",
    );
}

#[test]
fn imported_symbols_are_not_re_exported() {
    let mods = [
        ("leaf", "struct L { x: int }\nfn deep() -> int { 1 }"),
        (
            "mid",
            "import leaf::L;\nimport leaf::deep;\nfn use_it(l: L) -> int { l.x + deep() }",
        ),
    ];
    fails_mods("import mid::L;", &mods, "no item named `L`");
    fails_mods("fn f() -> int { mid::deep() }", &mods, "unknown path");
}

#[test]
fn errors_inside_imported_modules_carry_the_module_path() {
    let l = modules(&[("a::b", "fn bad() -> int { \"x\" }")]);
    let errs = compile_with_loader("import a::b;", &l, &catalog(), &MockDialect).unwrap_err();
    assert_eq!(errs[0].module, Some(vec!["a".to_string(), "b".to_string()]));
    let l = modules(&[("p", "fn bad( { }")]);
    let errs = compile_with_loader("import p;", &l, &catalog(), &MockDialect).unwrap_err();
    assert_eq!(errs[0].module, Some(vec!["p".to_string()]));
}

#[test]
fn entry_point_export_aliases_must_be_unique() {
    let m = (
        "m",
        "query q() { 1 }\nquery r() { 2 }\nmodify w() { schema::kv.filter(\\r -> r.k == 1).delete() }",
    );
    let out = ok_mods(
        "import m::q as a;\nimport m::r as b;\nimport m::w as c;",
        &[m],
    );
    assert_eq!(out.interface.queries.len(), 2);
    assert_eq!(out.interface.modifications[0].name, "c");
    fails_mods(
        "import m::q as a;\nimport m::r as a;",
        &[m],
        "duplicate exported entrypoint `a`",
    );
    fails_mods(
        "import m::q as c;\nimport m::w as c;",
        &[m],
        "duplicate exported entrypoint `c`",
    );
    fails_mods(
        "query q() { 3 }\nimport m::q;",
        &[m],
        "duplicate exported entrypoint `q`",
    );
}

#[test]
fn generic_items_work_across_modules() {
    ok_mods(
        r#"
import lib;
query q() {
    let b = lib::wrap(1);
    let c = lib::wrap("x");
    let n: int = lib::unwrap(b);
    let _s: string = lib::unwrap(c);
    let row: List<lib::Pair<int, string>> = [(n, "a")];
    len(row)
}
"#,
        &[(
            "lib",
            "struct Box<T> { v: T }\ntype Pair<A, B> = (A, B);\nfn wrap<T>(v: T) -> Box<T> { Box { v } }\nfn unwrap<T>(b: Box<T>) { b.v }",
        )],
    );
}

#[test]
#[ignore = "BUG: SEMANTICS 2.3 allows inline `a::b::f()`; after `import a;` it fails with `unknown path` because the first segment is treated only as module `a`"]
fn inline_submodule_path_works_when_parent_is_also_imported() {
    ok_mods(
        "import a;\nquery q() { a::parent() + a::b::child() }",
        &[
            ("a", "fn parent() -> int { 1 }"),
            ("a::b", "fn child() -> int { 2 }"),
        ],
    );
}

#[test]
#[ignore = "BUG (confirm spec): SEMANTICS 2.1 requires unique top-level value names; `import schema::kv;` plus `fn kv()` is accepted and the function is silently shadowed, but the spec does not say whether imports count as top-level names"]
fn top_level_function_may_not_collide_with_imported_table() {
    rejected("import schema::kv;\nfn kv() -> int { 1 }");
}

#[test]
#[ignore = "BUG: SEMANTICS 3.3 says aliases are interchangeable with their expansion, but struct literals/patterns and enum variants through an alias are unknown"]
fn aliases_to_structs_and_enums_work_in_literals_and_patterns() {
    ok(r#"
struct Point { x: int }
enum Mode { A, B }
type P = Point;
type M = Mode;
fn f(m: M) -> int {
    let p = P { x: 1 };
    let P { x } = p;
    match m { M::A => x, M::B => 2 }
}
"#);
}

// ---- Scoping ----

#[test]
fn block_scoping_shadowing_and_table_imports() {
    ok(r#"
import schema::kv;
query q(kv_archive: int) {
    let kv = kv.filter(\r -> r.k > kv_archive);
    let kv = kv.map(\r -> { r.k });
    { let kv = 1; let _ = kv + 1; }
    { import schema::kv; let _all = kv.limit(1); }
    kv
}
"#);
    fails(
        "fn f() -> int { { let x = 1; } x }",
        "unknown identifier `x`",
    );
    fails(
        "fn f() { { import schema::kv; } let _k = kv; }",
        "unknown identifier `kv`",
    );
    fails("fn f() -> int { let x = x; x }", "unknown identifier `x`");
    fails(
        "fn f() { import schema::kv; import schema::kv; }",
        "duplicate import",
    );
    fails("fn f() {}\nquery f() { 1 }", "duplicate query `f`");
    // Types and values live in separate namespaces.
    ok("struct Dup {}\nfn Dup() -> Dup { Dup {} }");
}

// ---- Type inference ----

#[test]
fn unifier_occurs_check_and_maybe_flattening() {
    let mut cx = TypeCtx::default();
    let v = cx.fresh_var();
    let err = cx.unify(&v, &InfType::list(v.clone())).unwrap_err();
    assert!(err.contains("infinite type"), "{err}");
    let w = cx.fresh_var();
    let f = InfType::Fn {
        param: Box::new(w.clone()),
        ret: Box::new(InfType::int()),
    };
    assert!(cx.unify(&f, &w).is_err());
    // Occurs check also sees through a chain of bindings.
    let (a, b) = (cx.fresh_var(), cx.fresh_var());
    cx.unify(&a, &InfType::Tuple(vec![b.clone()])).unwrap();
    assert!(cx.unify(&b, &InfType::list(a.clone())).is_err());

    // `Maybe<?t>` with `?t := Maybe<int>` resolves to `Maybe<int>`.
    let t = cx.fresh_var();
    let outer = InfType::maybe(t.clone());
    cx.unify(&t, &InfType::maybe(InfType::int())).unwrap();
    assert_eq!(cx.deep_resolve(&outer), InfType::maybe(InfType::int()));
    assert_eq!(cx.to_core(&outer).unwrap(), Type::maybe(Type::int()));
    let unresolved = cx.fresh_var();
    assert!(cx.to_core(&unresolved).is_err());
}

#[test]
fn unifier_coercion_and_branch_widening() {
    let mut cx = TypeCtx::default();
    let mi = InfType::maybe(InfType::int());
    assert!(cx.coerce(&InfType::int(), &mi).is_ok());
    assert!(cx.coerce(&mi, &InfType::int()).is_err());
    assert!(cx.unify(&InfType::int(), &mi).is_err());
    assert!(
        cx.coerce(&InfType::list(InfType::int()), &InfType::list(mi.clone()))
            .is_ok()
    );
    assert_eq!(cx.unify_branches(&InfType::int(), &mi).unwrap(), mi);
    assert_eq!(cx.unify_branches(&mi, &InfType::int()).unwrap(), mi);
    assert!(cx.unify_branches(&InfType::bool(), &mi).is_err());

    let rec = |k: &str| InfType::Record(BTreeMap::from([(k.to_string(), InfType::int())]));
    assert!(cx.unify(&rec("a"), &rec("a")).is_ok());
    assert!(
        cx.unify(&rec("a"), &rec("b"))
            .unwrap_err()
            .contains("missing field")
    );
    let pt = InfType::Ptr(Box::new(InfType::int()));
    assert!(cx.unify(&pt, &InfType::Ptr(Box::new(mi))).is_err());
    let s = InfType::Struct {
        id: rpcql_core::StructId(0),
        name: "S".into(),
        args: vec![],
    };
    assert!(cx.unify(&InfType::materialized(s.clone()), &s).is_err());
}

#[test]
fn script_inference_edge_cases() {
    fails("fn f() { let w = fn(g) -> g(g); }", "infinite type");
    fails("fn f() { let _x = []; }", "cannot infer type");
    fails("fn f() { let _x = unknown; }", "cannot infer type");
    ok(r#"
fn id<T>(x: T) -> T { x }
fn f() -> int {
    var xs = [];
    xs = append(xs, 1);
    var m = unknown;
    m = 5;
    let n: Maybe<int> = m;
    let s: string = id("a");
    let twice = fn(g, v) -> g(g(v));
    let g: fn(int) -> int = fn(a) -> a + 1;
    twice(g, id(1)) + (n ?? 0) + len(xs)
}
"#);
    // Lambda bindings are monomorphic; generic `fn`s are instantiated per call.
    fails(
        r#"fn f() { let i = fn(x) -> x; let _a = i(1); let _b = i("s"); }"#,
        "type mismatch",
    );
    fails("fn f<T>(x: T) -> int { x }", "type mismatch");
    fails("fn f<T, U>(x: T) -> U { x }", "type mismatch");
    fails("fn f<T, T>(x: T) {}", "duplicate type parameter");
}

#[test]
fn branch_unification_and_divergence() {
    ok(r#"
fn f(c: bool, m: Maybe<int>) -> Maybe<int> {
    let a = if c { 1 } else { unknown };
    let b = match m { unknown => 1, 0 => unknown, n => n };
    let d: int = if c { return unknown; } else { 3 };
    let e = if c { a } else if d == 3 { 2 } else { b };
    e
}
"#);
    fails(
        r#"fn f(c: bool) { let _x = if c { 1 } else { "a" }; }"#,
        "type mismatch",
    );
    fails("fn f(c: bool) -> int { if c { 1 } }", "without `else`");
    fails(
        "fn f(c: bool) -> int { if c { 1 } else { 2 } 3 }",
        "must evaluate to `()`",
    );
    // Relation branches need identical schemas; no column-level widening.
    fails(
        r"query q(c: bool) { if c { schema::users.map(\u -> { x: u.id }) } else { schema::users.map(\u -> { x: u.age }) } }",
        "type mismatch",
    );
}

#[test]
fn struct_and_enum_generic_arity_and_nominality() {
    fails(
        "struct B<T> { v: T }\nstruct A { b: B<int, int> }",
        "expects 1 type argument",
    );
    fails(
        "struct B<T> { v: T }\nfn f(b: B) {}",
        "expects 1 type argument",
    );
    fails(
        "type P<A> = (A, A);\nfn f(p: P<int, int>) {}",
        "expects 1 type argument",
    );
    fails("fn f(x: int<string>) {}", "cannot take type arguments");
    fails(
        "struct A { x: int }\nstruct B { x: int }\nfn f(a: A) -> B { a }",
        "type mismatch",
    );
    fails(
        "struct A { x: int }\nfn f() { let _a = A {}; }",
        "missing field `x`",
    );
    fails(
        "struct A { x: int }\nfn f() { let _a = A { x: 1, y: 2 }; }",
        "unknown field `y`",
    );
    fails("struct A { x: int, x: int }", "duplicate field");
    fails("enum E { A, A }", "duplicate variant");
    fails(
        "enum E { A { x: int } }\nfn f() { let _e = E::A; }",
        "must be constructed",
    );
    ok("enum E { P(int, int) }\nfn f() -> E { let mk = E::P; mk(1, 2) }");
}

#[test]
#[ignore = "BUG: wrong type-argument arity is only detected if the struct/enum was declared earlier; a forward reference `B<int, int>` to `struct B<T>` is accepted"]
fn generic_arity_is_checked_for_forward_references() {
    rejected("struct A { b: B<int, int> }\nstruct B<T> { v: T }");
}

#[test]
#[ignore = "BUG: SEMANTICS 3.4 infers omitted return types, but calling `fn id<T>(x: T) { x }` in the same module yields an uninstantiated `T` and fails to typecheck"]
fn generic_function_with_inferred_return_type_is_instantiated() {
    ok("fn id<T>(x: T) { x }\nfn g() -> int { id(1) }");
}

#[test]
#[ignore = "BUG: SEMANTICS 4.2 widens any `T` to `Maybe<T>`, but multi-argument calls compare argument tuples strictly and reject `f(1, 2)` for `f(a: Maybe<int>, b: int)`"]
fn arguments_widen_to_maybe_in_multi_parameter_calls() {
    ok("fn f(a: Maybe<int>, b: int) -> int { (a ?? 0) + b }\nfn g() -> int { f(1, 2) }");
}

#[test]
fn single_argument_calls_and_struct_fields_widen() {
    ok(r#"
struct S { a: Maybe<int>, xs: List<Maybe<int>> }
fn f(a: Maybe<int>) -> Maybe<int> { a }
fn g() -> Maybe<int> {
    let s = S { a: 1, xs: [1, unknown, 3] };
    f(2);
    if is_unknown(s.a) { return 4; }
    s.a
}
"#);
}

#[test]
#[ignore = "BUG: SEMANTICS 4.2 widening is not applied inside tuple literals: `let t: (Maybe<int>, int) = (1, 2);` is a type mismatch"]
fn tuple_literal_elements_widen_to_annotated_type() {
    ok("fn f() -> int { let t: (Maybe<int>, int) = (1, 2); t.1 }");
}

#[test]
#[ignore = "BUG: arithmetic on not-yet-inferred lambda parameters is never re-checked, so `(fn(a, b) -> a + b)(true, false)` typechecks as `bool`"]
fn arithmetic_constraints_on_inferred_params_are_checked() {
    rejected("fn f() { let add = fn(a, b) -> a + b; let _x = add(true, false); }");
}

#[test]
#[ignore = "BUG: equality on a deferred callback field is never re-checked, so comparing non-equatable `json` columns through an unannotated callback is accepted"]
fn equatable_constraint_is_checked_for_deferred_callback_fields() {
    fails(
        r"query q() { schema::users.filter(\u -> u.meta == u.meta).map(\u -> { u.id }) }",
        "does not support equality",
    );
    rejected(
        r"query q() { let p = \u -> u.meta == u.meta; schema::users.filter(p).map(\u -> { u.id }) }",
    );
}

#[test]
#[ignore = "BUG: capturing an unannotated lambda parameter skips the capturable-type check, so a `List<int>` can be captured as a scalar value"]
fn capturable_type_is_checked_for_inferred_lambda_params() {
    rejected(
        r#"
query q() {
    let g = fn(v) -> schema::kv.filter(\r -> is_unknown(v));
    let _q = g([1, 2]);
    1
}
"#,
    );
}

#[test]
#[ignore = "BUG: ordering operators are only validated for scalars and pointers; `users < users` on relations typechecks as `bool`"]
fn ordering_is_rejected_on_non_scalar_types() {
    rejected("fn f() -> bool { schema::users < schema::users }");
}

#[test]
#[ignore = "BUG: SEMANTICS 3.2 requires `rel R` to have a record row type, but `rel int` is accepted in type annotations"]
fn rel_type_requires_a_record_row() {
    rejected("fn f(q: rel int) -> rel int { q.limit(1) }");
}

#[test]
#[ignore = "BUG: `first()`/`one()` do not inspect fields, yet they reject a generic `rel R` receiver (`limit`, `distinct`, and `filter` accept it)"]
fn generic_relation_helpers_may_use_first_and_one() {
    ok("fn trimmed<R>(q: rel R) -> rel R { q.limit(1).distinct() }");
    ok("fn head<R>(q: rel R) -> First<R> { q.first() }");
}

#[test]
#[ignore = "BUG: type parameters unify by index across functions, so `pick<A, B>` may return `id(b)` as `A` when generic `id<T>` has an inferred return type; `pick(1, \"boom\")` then returns a string as `int`"]
fn type_parameters_of_different_functions_do_not_unify() {
    rejected("fn pick<A, B>(a: A, b: B) -> A { id(b) }\nfn id<T>(x: T) { x }");
}

#[test]
#[ignore = "BUG: plain `let` destructures a `Maybe` tuple, which fails at runtime on `unknown`; SEMANTICS 4.2 forbids implicit narrowing"]
fn plain_let_rejects_destructuring_a_maybe_tuple() {
    rejected("fn f(p: Maybe<(int, int)>) -> int { let (a, b) = p; a + b }");
}

#[test]
#[ignore = "BUG: `typeof` over an enum or struct declared later panics the compiler (`no entry found for key` in checker.rs), although SEMANTICS 2.1 makes top-level types visible throughout"]
fn typeof_over_a_later_enum_does_not_panic() {
    ok("enum Color { Red }\nstruct S { c: typeof(Color::Red) }");
    ok("struct S { c: typeof(Color::Red) }\nenum Color { Red }");
}

#[test]
#[ignore = "BUG: `typeof(b())` in a signature fails with an unknown identifier when `fn b` is declared later in the module (SEMANTICS 2.1 makes top-level fns visible throughout)"]
fn typeof_sees_functions_declared_later() {
    ok("fn b() -> int { 1 }\nfn a(x: typeof(b())) -> int { x }");
    ok("fn a(x: typeof(b())) -> int { x }\nfn b() -> int { 1 }");
}

fn lambda_captures(e: &ExprIr) -> (&[LocalId], &ExprIr) {
    match &e.kind {
        ExprIrKind::Lambda { captures, body, .. } => (captures, body),
        other => panic!("expected lambda, found {other:?}"),
    }
}

#[test]
#[ignore = "BUG: a variable used only by a nested lambda is missing from the enclosing lambda's capture list, so the inner closure cannot read it at runtime"]
fn nested_lambda_captures_propagate_to_enclosing_lambda() {
    let out = ok("fn f(z: int) { fn(x: int) -> fn(y: int) -> y + z }");
    let func = &out.module.functions[0];
    let z = func.locals.iter().find(|l| l.name == "z").unwrap().id;
    let (outer, body) = lambda_captures(func.body.tail.as_ref().unwrap());
    let (inner, _) = lambda_captures(body);
    assert!(inner.contains(&z));
    assert!(outer.contains(&z), "outer captures: {outer:?}");
}

#[test]
#[ignore = "BUG (confirm spec): comparisons lift over `Maybe` (SEMANTICS 4.3), but `let p = \\u -> u.age > 5; users.filter(p)` fails because the deferred field is fixed to `int` before the nullable column type is known"]
fn deferred_callback_field_may_be_nullable() {
    ok(r"query q() { let p = \u -> u.age > 5; schema::users.filter(p).map(\u -> { u.id }) }");
}

// ---- Nullability ----

#[test]
fn nullable_operators_lift_and_never_narrow() {
    ok(r#"
fn f(a: Maybe<int>, b: int, c: Maybe<bool>) -> bool {
    let x: Maybe<int> = -a + b * 2;
    let y: Maybe<bool> = a == b;
    let z: Maybe<bool> = !c && (b > 1);
    let w: bool = b in [1, 2];
    let v: Maybe<bool> = a in [1, 2];
    let u: int = a ?? unknown ?? b;
    let same: int = b ?? 1;
    (y ?? false) && w && (z ?? v ?? true) && ((x ?? 0) == u + same)
}
"#);
    fails("fn f(a: Maybe<int>) -> int { a + 1 }", "type mismatch");
    fails(
        "fn f(a: Maybe<int>, b: Maybe<int>) -> int { a ?? b }",
        "type mismatch",
    );
    fails("fn f(c: Maybe<bool>) { while c {} }", "plain type `bool`");
    fails("fn f(a: int) { a && true; }", "requires `bool`");
    fails(r#"fn f(a: int) { a + "x"; }"#, "not supported");
    fails(r#"fn f(a: int) { a == "x"; }"#, "cannot compare");
    fails("fn f(a: int) { a in 5; }", "must be a `List<T>`");
}

#[test]
fn maybe_flattens_through_generics_aliases_and_joins() {
    ok(r#"
type Opt<T> = Maybe<T>;
struct Box<T> { v: Maybe<T> }
fn f(a: Opt<Opt<Maybe<int>>>, b: Box<Maybe<int>>) -> int { (a ?? 0) + (b.v ?? 0) }
query q() -> rel { id: int, note: Maybe<string>, amount: Maybe<int> } {
    schema::users.left_join(
        schema::orders,
        \(u, o) -> u.id == o.user_id,
        \(u, o) -> { id: u.id, note: o.note, amount: o.amount },
    )
}
"#);
}

#[test]
fn query_phase_nullability() {
    ok(r#"
query q(lim: Maybe<int>) -> rel { a: Maybe<int>, b: int, c: Maybe<bool>, d: Maybe<string> } {
    schema::orders.map(\o -> {
        a: if o.note == "x" { o.amount } else { unknown },
        b: lim ?? o.amount,
        c: o.amount > lim,
        d: lower(o.note),
    })
}
"#);
    // `lower(string)` is lifted, so its result cannot be used as a plain string.
    fails(
        r"query q() -> rel { d: string } { schema::orders.map(\o -> { d: lower(o.note) }) }",
        "type mismatch",
    );
    fails(
        r"query q() { schema::orders.map(\o -> { x: [1] }) }",
        "expected query expression",
    );
}

// ---- cast ----

#[test]
fn cast_targets_nullability_and_errors() {
    let out = ok(r#"
type Id = int64;
type Ident = Id;
query q(x: Maybe<int>) -> rel { a: int64, b: Maybe<string>, c: Maybe<float64> } {
    let n: Maybe<int64> = cast(x, Ident);
    let _s: string = cast(1 + 2, string);
    let _f: float64 = cast(cast("1", int), float64);
    schema::orders
        .filter(\o -> cast(o.amount, Id) == n)
        .map(\o -> { a: cast(o.order_id, Ident), b: cast(o.note, string), c: cast(x, float64) })
}
"#);
    assert_eq!(footprint(&out, "orders"), ["amount", "note", "order_id"]);
    ok_mods(
        "fn f() -> string { cast(1, m::Text) }",
        &[("m", "type Text = string;")],
    );
    fails("fn f() { cast(1); }", "expects 2 arguments");
    fails("fn f() { cast(1, int, int); }", "expects 2 arguments");
    fails("fn f() { cast(1, 2); }", "must be a scalar type name");
    fails("fn f() { cast(1, nope); }", "is not a scalar type");
    fails(
        "struct S {}\nfn f() { cast(1, S); }",
        "is not a scalar type",
    );
    fails(
        "type M = Maybe<int>;\nfn f() { cast(1, M); }",
        "not a scalar type",
    );
    fails("fn f() { cast([1], string); }", "expects a scalar value");
    fails(
        r"query q() { schema::kv.map(\r -> { x: cast(r, string) }) }",
        "scalar",
    );
}

#[test]
fn cast_inside_aggregates_and_dialect_restrictions() {
    ok(r#"
query q() -> rel { user_id: int, avg_x: Maybe<float64>, n: float64 } {
    schema::orders.group_by(:user_id, \o -> {
        user_id: o.user_id,
        avg_x: avg(cast(o.amount, float64)),
        n: cast(count(), float64),
    })
}
"#);
    fails(
        r"query q() { schema::orders.group_by(:user_id, \o -> { x: cast(o.amount, string) }) }",
        "non-grouping field `amount`",
    );
    let d = CapDialect(Capabilities::default());
    assert!(compile("fn f() -> string { cast(1, string) }", &catalog(), &d).is_ok());
    let msg = render(&compile("fn f() { cast(1, uuid); }", &catalog(), &d));
    assert!(msg.contains("cannot cast `int` to `uuid`"), "{msg}");
}

#[test]
#[ignore = "BUG (confirm spec): a user alias `type uuid = string;` shadows the scalar in annotations but not in `cast(x, uuid)` (SEMANTICS 3.3 makes aliases interchangeable, but 5.4 defines the cast target as a dialect scalar)"]
fn cast_target_resolves_user_alias_before_dialect_scalar() {
    ok("type uuid = string;\nfn f() -> uuid { cast(1, uuid) }");
}

// ---- Aggregates and windows ----

#[test]
fn group_level_rules_for_updates_nested_ifs_and_captures() {
    ok(r#"
query q(bonus: int) -> rel { user_id: int, total: Maybe<int>, big: bool } {
    schema::orders
        .map(\o -> { o.user_id, o.amount })
        .group_by(:user_id, \o -> o {
            -amount,
            total: sum(o.amount + bonus),
            big: if max(o.amount) > bonus { true } else { false },
        })
}
"#);
    let g = |p: &str| format!(r"query q() {{ schema::orders.group_by(:user_id, \o -> {p}) }}");
    fails(&g("o { n: count() }"), "retains non-grouping field");
    fails(&g("o"), "not a grouping key");
    fails(
        &g("{ x: count_distinct(sum(o.amount)) }"),
        "nested aggregate",
    );
    fails(&g("{ x: sum(o.status) }"), "requires a numeric argument");
    fails(&g("{ x: count(o.amount, o.amount) }"), "expects 1 argument");
    fails(
        r"query q() { schema::orders.group_by(:user_id, :user_id, \o -> { n: count() }) }",
        "duplicate grouping key",
    );
    fails(
        r"query q() { schema::orders.group_by(:nope, \o -> { n: count() }) }",
        "unknown grouping key",
    );
    fails(
        r"query q() { schema::users.aggregate(\u -> { m: max(u.meta) }) }",
        "orderable",
    );
    fails(
        r"query q() { schema::users.aggregate(\u -> { id: u.id }) }",
        "non-grouping field",
    );
}

#[test]
fn window_frame_bounds_edge_cases() {
    let w = |f: &str| {
        format!(
            r"query q() {{ schema::orders.window(sort(:amount), {f}, \o -> {{ s: sum(o.amount) }}) }}"
        )
    };
    for f in [
        "rows(@-0..=@+0)",
        "rows(@+1..=@+3)",
        "rows(@-3..=@-1)",
        "rows(@-2..=@-2)",
        "rows(@..=)",
        "rows(..=@-1)",
        "range(..=)",
        "range(@..=@)",
        "range(@-1_000..=@)",
    ] {
        ok(&w(f));
    }
    for f in [
        "rows(@+3..=@+1)",
        "rows(@+1..=@)",
        "rows(@+1..=@-1)",
        "range(@..=@-5)",
    ] {
        fails(&w(f), "frame start cannot follow frame end");
    }
    // Offsets that normalize to CURRENT ROW do not need a numeric key.
    ok(r"query q() { schema::orders.window(sort(:status), range(@-0..=@), \o -> { n: count() }) }");
    // A nullable numeric sort key is still numeric.
    ok(r"query q() { schema::users.window(sort(:age), range(@-1..=@), \u -> { n: count() }) }");
}

#[test]
fn window_nesting_chaining_and_key_validation() {
    ok(r#"
query q() -> rel { order_id: int, r: int, best: Maybe<int>, gap: int } {
    schema::orders
        .window(partition(:user_id), sort(:amount desc), \o -> { o.order_id, r: rank(), o.amount })
        .window(partition(:r), sort(:amount), \o -> {
            o.order_id,
            o.r,
            best: if o.r == 1 { max(o.amount) } else { unknown },
            gap: o.amount - lag(o.amount, 1, o.amount) + row_number(),
        })
}
"#);
    let w = |p: &str| {
        format!(r"query q() {{ schema::orders.window(sort(:amount), \o -> {{ x: {p} }}) }}")
    };
    fails(&w("lag(row_number())"), "nested");
    fails(&w("sum(lag(o.amount))"), "nested");
    fails(&w("ntile(count())"), "nested");
    fails(&w("row_number(1)"), "expects 0 arguments");
    fails(&w("lag()"), "expects 1 to 3 arguments");
    fails(&w("nth_value(o.amount)"), "expects 2 arguments");
    fails(&w("nth_value(o.amount, 0)"), "must be positive");
    fails(&w("ntile(0)"), "must be positive");
    fails(&w(r#"lag(o.amount, 1, "x")"#), "type mismatch");
    fails(
        r"query q() { schema::orders.window(partition(:nope), \o -> { n: count() }) }",
        "unknown partition key",
    );
    fails(
        r"query q() { schema::orders.window(partition(:user_id, :user_id), \o -> { n: count() }) }",
        "duplicate partition key",
    );
    fails(
        r"query q() { schema::users.window(sort(:meta), \u -> { n: count() }) }",
        "non-orderable field",
    );
}

#[test]
#[ignore = "BUG: SEMANTICS 6.6b types `ntile(n: int)`, `nth_value(x, n: int)`, and `lag` offsets as int, but string arguments are accepted unchecked"]
fn window_function_integer_arguments_are_typechecked() {
    rejected(r#"query q() { schema::orders.window(sort(:amount), \o -> { x: ntile("four") }) }"#);
    rejected(
        r#"query q() { schema::orders.window(sort(:amount), \o -> { x: lag(o.amount, "one") }) }"#,
    );
}

#[test]
#[ignore = "BUG (confirm spec): the checker's `offset must be non-negative` error never fires for `lag(x, -1)` because `-1` is a unary expression, not a literal; SEMANTICS 6.6b does not state the rule"]
fn window_negative_literal_offset_is_rejected() {
    fails(
        r"query q() { schema::orders.window(sort(:amount), \o -> { x: lag(o.amount, -1) }) }",
        "must be non-negative",
    );
}

#[test]
#[ignore = "BUG: SEMANTICS 6.5 defines `count(e)` over a column value `T`/`Maybe<T>`, but `count(o)` over the whole row typechecks and then fails in SQL lowering (`unsupported ScalarIr node`)"]
fn count_rejects_a_whole_row_argument() {
    rejected(r"query q() { schema::orders.aggregate(\o -> { n: count(o) }) }");
}

// ---- Joins ----

#[test]
fn equi_join_key_merging_edge_cases() {
    // Swapped operands, parentheses, and an annotated parameter still merge.
    ok(r#"
query q() -> rel { k: int, a: string, b: string } {
    let l = schema::kv.map(\r -> { r.k, a: r.v });
    let r = schema::kv_archive.map(\r -> { r.k, b: r.v });
    l.inner_join(r, \(x, y) -> (x.a != y.b && (y.k == x.k)))
}
query typed() -> rel { k: int, a: string, b: string } {
    let l = schema::kv.map(\r -> { r.k, a: r.v });
    let r = schema::kv_archive.map(\r -> { r.k, b: r.v });
    l.inner_join(r, \(x, y): ({ k: int, a: string }, { k: int, b: string }) -> x.k == y.k)
}
"#);
    let j = |p: &str| {
        format!(
            r"query q() {{
                let l = schema::kv.map(\r -> {{ r.k, a: r.v }});
                let r = schema::kv_archive.map(\r -> {{ r.k, b: r.v }});
                {p}
            }}"
        )
    };
    for p in [
        r"l.inner_join(r, \(x, y) -> !(x.k != y.k))",
        r"l.inner_join(r, \(x, y) -> if x.k == y.k { true } else { false })",
        r"l.inner_join(r, \(x, y) -> x.k == x.k)",
        r"l.inner_join(r, \(x, y) -> x.k + 0 == y.k)",
        // A captured predicate never contributes merge keys.
        r"let p = \(x, y) -> x.k == y.k; l.inner_join(r, p)",
    ] {
        fails(&j(p), "duplicate field `k`");
    }
}

#[test]
fn join_nullability_in_projection_but_not_in_predicate() {
    ok(r#"
query q() -> rel { l: Maybe<int>, r: Maybe<int> } {
    schema::kv.outer_join(
        schema::kv_archive,
        \(a, b) -> a.k + b.k > 0 && !(a.v == b.v),
        \(a, b) -> { l: a.k, r: b.k },
    )
}
"#);
    let j = |op: &str, ret: &str| {
        format!(
            r"query q() -> rel {{ l: {ret}, r: int }} {{
                schema::kv.{op}(schema::kv_archive, \(a, b) -> a.k == b.k, \(a, b) -> {{ l: a.k, r: b.k }})
            }}"
        )
    };
    ok(&j("inner_join", "int"));
    ok(&j("right_join", "Maybe<int>"));
    fails(&j("left_join", "int"), "type mismatch");
    fails(
        "query q() { schema::kv.inner_join(schema::kv_archive) }",
        "2 to 3 arguments",
    );
    fails(
        r"query q() { schema::kv.inner_join(1, \(a, b) -> true) }",
        "requires a relation",
    );
    fails(
        r"query q() { schema::kv.inner_join(schema::kv_archive, \(a, b) -> a.k, \(a, b) -> { a.k }) }",
        "must return `bool`",
    );
}

#[test]
fn filter_join_and_exclude_join_keep_left_columns() {
    let out = ok(r#"
query q(min: int) -> rel { k: int, v: string } {
    schema::kv
        .map(\r -> { r.k, r.v })
        .filter_join(schema::kv_archive, \(a, b) -> a.k == b.k)
        .exclude_join(schema::orders, \(a, o) -> a.k == o.order_id && o.note != "x" && o.amount > min)
}
"#);
    assert_eq!(footprint(&out, "kv_archive"), ["k"]);
    assert_eq!(footprint(&out, "orders"), ["amount", "note", "order_id"]);
    fails(
        r"query q() { schema::kv.filter_join(schema::kv_archive, \(a, b) -> true, \(a, b) -> { a.k }) }",
        "expects 2 arguments",
    );
    fails(
        r"query q() { schema::kv.exclude_join(schema::kv_archive, \(a, b) -> a.k == b.k) }",
        "explicitly project",
    );
    fails(
        r"query q() { schema::kv.map(\r -> { r.k }).filter_join(schema::kv_archive, \(a, b) -> a.v == b.v) }",
        "unknown field `v`",
    );
}

#[test]
#[ignore = "BUG: duplicate names in one pattern are an error (SEMANTICS 5.2), but the callback pattern `\\(a, a) -> ...` is accepted and the second row wins"]
fn duplicate_callback_parameter_names_are_rejected() {
    rejected(
        r"query q() { schema::kv.inner_join(schema::kv_archive, \(a, a) -> true, \(a, b) -> { a.k }) }",
    );
}

// ---- Modifications ----

#[test]
fn update_and_delete_accept_only_filtered_base_tables() {
    ok(r#"
fn target() { schema::items.filter(\i -> i.price > 0) }
modify a() {
    target()
        .filter_join(schema::price_feed, \(i, p) -> i.id == p.item_id)
        .update(\i -> i { price: i.price + 1 } { stock: 0 })
}
modify b() { schema::items.exclude_join(schema::price_feed, \(i, p) -> i.id == p.item_id).delete() }
modify c() { schema::items.filter(\_ -> true).delete().returning(\i -> { i.id, i.label }) }
"#);
    for op in [
        "sort(:id)",
        "limit(1)",
        "offset(1)",
        "distinct()",
        "union(schema::items)",
        r"map(\i -> i)",
        r"inner_join(schema::kv, \(i, k) -> i.id == k.k, \(i, k) -> { i.id })",
    ] {
        fails(
            &format!(r"modify m() {{ schema::items.filter(\i -> i.id == 1).{op}.delete() }}"),
            "only target a single imported base table",
        );
    }
    // Both branches must be filtered.
    fails(
        r"modify m(c: bool) { let t = if c { schema::items.filter(\i -> i.id == 1) } else { schema::items }; t.delete() }",
        "requires at least one",
    );
}

#[test]
fn updater_shape_rules_apply_to_update_from_join() {
    ok(r#"
modify sync(floor: int) {
    schema::items
        .update_from_join(
            schema::price_feed.filter(\p -> p.new_price > floor),
            \(i, p) -> i.id == p.item_id,
            \(i, p) -> i { price: p.new_price, stock: i.stock ?? 0 },
        )
        .returning(\i -> { i.id, i.price })
}
"#);
    let u = |upd: &str| {
        format!(
            r"modify m() {{ schema::items.update_from_join(schema::price_feed, \(i, p) -> i.id == p.item_id, {upd}) }}"
        )
    };
    fails(&u(r"\(i, p) -> i"), "must assign at least one column");
    fails(
        &u(r"\(i, p) -> i { label: p.source }"),
        "cannot update generated column",
    );
    fails(&u(r"\(i, p) -> i { nope: 1 }"), "unknown column `nope`");
    fails(&u(r"\(i, p) -> i { price: p.source }"), "type mismatch");
    fails(&u(r"\(i, p) -> p { new_price: 1 }"), "unknown column");
    fails(&u(r"\(i, p) -> i { -stock }"), "preserve all columns");
    fails(
        "modify m() { schema::items.update_from_join(schema::price_feed) }",
        "expects 3 arguments",
    );
    fails(
        r"modify m() { schema::items.limit(1).update_from_join(schema::price_feed, \(i, p) -> true, \(i, p) -> i { price: 1 }) }",
        "single imported base table",
    );
}

#[test]
#[ignore = "BUG: the updater must return the target row (SEMANTICS 7.2b), but returning the source row `s { v: \"x\" }` is accepted when both tables share a row type"]
fn update_from_join_updater_must_update_the_target_row() {
    rejected(
        r#"modify m() { schema::kv.update_from_join(schema::kv_archive, \(t, s) -> t.k == s.k, \(t, s) -> s { v: "x" }) }"#,
    );
}

#[test]
#[ignore = "BUG: the `on_conflict` updater must return `existing { ... }` (SEMANTICS 7.4), but `excluded { ... }` is accepted"]
fn on_conflict_updater_must_update_the_existing_row() {
    rejected(
        r#"modify m() { schema::kv.insert({ k: 1, v: "a" }).on_conflict(:k, \(e, x) -> x { v: "b" }) }"#,
    );
}

#[test]
fn insert_sources_and_column_rules() {
    ok(r#"
struct Opts { name: string }
modify record(o: Opts) { schema::items.insert({ o.name, price: 1 + 2, stock: unknown }) }
"#);
    // `int` list-struct fields widen into nullable columns.
    ok(r#"
struct New { name: string, price: int, stock: int }
modify bulk(rows: List<New>) {
    schema::items.insert(rows).on_conflict(:id, \(e, x) -> e { price: x.price }).returning(\r -> { r.id })
}
"#);
    let ins = |r: &str| format!("modify m() {{ schema::items.insert({{ {r} }}) }}");
    fails(&ins(r#"name: "a", price: 1, name: "b""#), "duplicate");
    fails(
        &ins(r#"name: "a", price: 1, nope: 1"#),
        "unknown column `nope`",
    );
    fails(&ins(r#"name: unknown, price: 1"#), "type mismatch");
    fails(&ins(r#"name: "a""#), "missing required column `price`");
    fails(&ins(r#"name: "a", price: count()"#), "aggregate function");
    fails(&ins("name: r.name, price: 1"), "unknown identifier `r`");
}

#[test]
fn modification_results_are_values_with_known_targets() {
    ok(r#"
modify a(c: bool) {
    let m = if c {
        schema::kv.insert({ k: 1, v: "a" })
    } else {
        schema::kv.filter(\r -> r.k == 1).delete()
    };
    m.returning(\r -> { r.k })
}
"#);
    fails(
        r#"
modify a(c: bool) {
    let m = if c { schema::kv.insert({ k: 1, v: "a" }) } else { schema::users.filter(\u -> u.id == 1).delete() };
    m.returning(\r -> { r.k })
}
"#,
        "not uniquely known",
    );
    // Same row type, different tables.
    fails(
        r#"
modify a(c: bool) {
    let m = if c { schema::kv.insert({ k: 1, v: "a" }) } else { schema::kv_archive.insert({ k: 1, v: "a" }) };
    m.returning(\r -> { r.k })
}
"#,
        "single statically known target table",
    );
    fails(
        r"modify a() { schema::kv.filter(\r -> true).delete().returning(\r -> { r.k }).returning(\r -> { r.k }) }",
        "more than once",
    );
}

#[test]
#[ignore = "BUG: `.returning` is valid when every `match` arm targets the same table (SEMANTICS 7.5), but any `match` receiver is reported as not uniquely known (`if` works)"]
fn returning_on_match_with_one_target_table() {
    ok(r#"
modify a(n: int) {
    let m = match n {
        0 => schema::kv.insert({ k: 1, v: "a" }),
        _ => schema::kv.filter(\r -> r.k == n).delete(),
    };
    m.returning(\r -> { r.k })
}
"#);
}

#[test]
fn returning_on_conditionally_reassigned_modification_is_rejected() {
    fails(
        r#"
modify a(c: bool) {
    var m = schema::kv.insert({ k: 1, v: "a" });
    if c { m = schema::users.filter(\u -> u.id == 1).delete(); }
    m.returning(\u -> { u.name })
}
"#,
        "single statically known target table",
    );
}

#[test]
#[ignore = "BUG: `.delete()` on an unfiltered table must be a compile-time error (SEMANTICS 7.3), but the check is skipped when the table arrives through struct destructuring"]
fn unfiltered_delete_via_destructured_struct_is_rejected() {
    rejected(
        r#"
struct Holder { t: typeof(schema::kv) }
modify wipe() {
    let Holder { t } = Holder { t: schema::kv };
    t.delete()
}
"#,
    );
}

#[test]
#[ignore = "BUG: `.delete()` on an unfiltered table must be a compile-time error (SEMANTICS 7.3), but the check is skipped when the table is a script-lambda parameter"]
fn unfiltered_delete_via_lambda_parameter_is_rejected() {
    rejected(
        r"modify wipe() { let del = fn(t: typeof(schema::kv)) -> t.delete(); del(schema::kv) }",
    );
}

// ---- Row locking ----

#[test]
fn lock_placement_and_modifiers() {
    let out = ok(r#"
query a() { schema::kv.map(\r -> { r.k }).sort(:k).limit(1).lock_for_update(skip_locked) }
query b() { schema::kv.map(\r -> { r.k }).one().lock_for_share(nowait) }
query c(x: bool) {
    let q = schema::kv.map(\r -> { r.k });
    if x { q.lock_for_update() } else { q }
}
query plain() { schema::kv.map(\r -> { r.k }) }
"#);
    let flags: Vec<bool> = out
        .module
        .queries
        .iter()
        .map(|q| q.uses_row_locking)
        .collect();
    assert_eq!(flags, [true, true, true, false]);

    let q = |s: &str| format!(r"query q() {{ let q = schema::kv.map(\r -> {{ r.k }}); {s} }}");
    fails(
        &q("q.lock_for_update().limit(1)"),
        "must be the final operation",
    );
    fails(
        &q("q.lock_for_update().first()"),
        "must be the final operation",
    );
    fails(
        &q("let l = q.lock_for_update(); l.limit(1)"),
        "must be the final operation",
    );
    fails(
        &q("({ q.lock_for_update() }).limit(1)"),
        "must be the final operation",
    );
    fails(&q("q.union(q).lock_for_share()"), "set operations");
    fails(
        &q("q.distinct().limit(1).first().lock_for_update()"),
        "distinct",
    );
    fails(&q("q.lock_for_update().lock_for_share()"), "more than once");
    fails(
        &q("q.lock_for_update(wait)"),
        "unknown `lock_for_update` modifier",
    );
    fails(&q("q.lock_for_update(1)"), "modifier must be");
    fails(
        &q("q.lock_for_update(nowait, skip_locked)"),
        "at most 1 argument",
    );
    fails(
        &q("let f = fn() -> q.lock_for_update(); f()"),
        "directly inside a `query`",
    );
    fails(
        r"fn h() { schema::kv.lock_for_update() }",
        "directly inside a `query`",
    );
    fails(
        r"modify m() { schema::kv.filter(\r -> true).lock_for_update().delete() }",
        "directly inside a `query`",
    );
}

#[test]
#[ignore = "BUG: locking must be terminal (SEMANTICS 6.11), but chaining after an `if let` whose branch is locked is accepted"]
fn lock_is_terminal_through_if_let() {
    rejected(
        r"query q(n: Maybe<int>) {
            let q = schema::kv.map(\r -> { r.k });
            let l = if let x = n { q.limit(x).lock_for_update() } else { q };
            l.limit(1)
        }",
    );
}

#[test]
#[ignore = "BUG: locking must be terminal (SEMANTICS 6.11), but chaining after destructuring a locked relation out of a tuple is accepted"]
fn lock_is_terminal_through_tuple_destructuring() {
    rejected(
        r"query q() {
            let (l, _n) = (schema::kv.map(\r -> { r.k }).lock_for_update(), 1);
            l.limit(1)
        }",
    );
}

#[test]
#[ignore = "BUG: locking must be terminal (SEMANTICS 6.11), but an unlocked assignment in the `else` branch clears the locked state set in the `then` branch"]
fn lock_is_terminal_through_branch_assignment() {
    rejected(
        r"query q(c: bool) {
            let q = schema::kv.map(\r -> { r.k });
            var l = q;
            if c { l = q.lock_for_update(); } else { l = q; }
            l.limit(1)
        }",
    );
}

#[test]
#[ignore = "BUG: locking a `distinct` relation is rejected inline (SEMANTICS 6.11) but accepted once the relation is bound with `let`"]
fn lock_on_distinct_is_rejected_through_let_binding() {
    rejected(
        r"query q() { let d = schema::kv.map(\r -> { r.k }).distinct(); d.lock_for_update() }",
    );
}

// ---- Dialect capabilities ----

#[test]
fn capability_flags_gate_operations() {
    let check = |caps: Capabilities, src: &str, needle: &str| {
        let msg = render(&compile(src, &catalog(), &CapDialect(caps)));
        assert!(msg.contains(needle), "expected `{needle}`, got: {msg}");
    };
    let all = Capabilities::default();
    check(
        Capabilities {
            returning: false,
            ..all
        },
        r"modify m() { schema::kv.filter(\r -> true).delete().returning(\r -> { r.k }) }",
        "does not support `returning`",
    );
    check(
        Capabilities {
            targeted_on_conflict: false,
            ..all
        },
        r#"modify m() { schema::kv.insert({ k: 1, v: "a" }).on_conflict(:k) }"#,
        "targeted `on_conflict",
    );
    check(
        Capabilities {
            full_outer_join: false,
            ..all
        },
        r"query q() { schema::kv.outer_join(schema::orders, \(a, b) -> true, \(a, b) -> { a.k }) }",
        "outer_join",
    );
    check(
        Capabilities {
            row_locking: false,
            ..all
        },
        r"query q() { schema::kv.map(\r -> { r.k }).lock_for_share() }",
        "does not support row locking",
    );
    let no_mods = Capabilities {
        row_lock_share_modifiers: false,
        ..all
    };
    check(
        no_mods,
        r"query q() { schema::kv.map(\r -> { r.k }).lock_for_share(skip_locked) }",
        "does not support `skip_locked`",
    );
    let bare = r"query q() { schema::kv.map(\r -> { r.k }).lock_for_share() }";
    assert!(compile(bare, &catalog(), &CapDialect(no_mods)).is_ok());
    let unframed = Capabilities {
        framed_ranking_windows: false,
        ..all
    };
    check(
        unframed,
        r"query q() { schema::kv.window(sort(:k), rows(..=@), \r -> { n: rank() }) }",
        "explicit window frame",
    );
    let agg = r"query q() { schema::kv.window(sort(:k), rows(..=@), \r -> { n: count(), f: first_value(r.k) }) }";
    assert!(compile(agg, &catalog(), &CapDialect(unframed)).is_ok());
}

// ---- Explicit projection ----

#[test]
fn explicitness_through_helpers_captured_callbacks_and_branches() {
    ok(r#"
fn page<R>(q: rel R, n: int) -> rel R { q.limit(n).offset(0) }
fn choose(c: bool) {
    if c { return schema::kv.map(\r -> { r.k }); }
    schema::kv_archive.map(\r -> { r.k })
}
query a() { page(schema::kv.map(\r -> { r.k }), 3) }
query b(c: bool) { choose(c).distinct() }
query d() { let proj = \r -> { k: r.k }; schema::kv.map(proj) }
query e(n: Maybe<int>) {
    let q = schema::kv.map(\r -> { r.k });
    if let x = n { q.limit(x) } else { q }
}
"#);
    let bad = "must explicitly project";
    fails(
        "fn page<R>(q: rel R) -> rel R { q.limit(1) }\nquery a() { page(schema::kv) }",
        bad,
    );
    fails(
        r"query a() { schema::kv.map(\r -> { r.k, r.v }).union(schema::kv) }",
        bad,
    );
    fails(r"query a() { let id = \r -> r; schema::kv.map(id) }", bad);
    fails(
        "query a() { schema::kv.map(\\r -> r { k: 1, v: \"x\" }) }",
        bad,
    );
    fails("query a() { (schema::kv.one(), 1) }", bad);
}

#[test]
#[ignore = "BUG: an unprojected table scan must be rejected at a query return (SEMANTICS 2.4), but it is accepted after struct destructuring"]
fn implicit_projection_is_rejected_through_struct_destructuring() {
    rejected(
        r#"
struct Holder { t: typeof(schema::kv) }
query q() { let Holder { t } = Holder { t: schema::kv }; t }
"#,
    );
}

#[test]
fn implicit_projection_is_rejected_through_for_loop_binding() {
    fails(
        r"query q() { for t in [schema::kv] { return t; } schema::kv.map(\r -> { r.k, r.v }) }",
        "must explicitly project",
    );
}

#[test]
#[ignore = "BUG: loop bodies are analyzed once, so an implicit relation that reaches the result on the second iteration (`a = b; b = kv;`) is accepted"]
fn implicit_projection_is_rejected_when_carried_by_a_loop() {
    rejected(
        r#"
query q(n: int) {
    var a = schema::kv.map(\r -> { r.k, r.v });
    var b = a;
    var i = 0;
    while i < n { a = b; b = schema::kv; i = i + 1; }
    a
}
"#,
    );
}

#[test]
#[ignore = "BUG: an explicit projection is reported as implicit when the sibling `else` branch returns early (diverges)"]
fn explicit_projection_survives_a_diverging_else_branch() {
    ok(r"query q(c: bool) {
        let r = if c { schema::kv.map(\r -> { r.k }) } else { return schema::kv_archive.map(\r -> { r.k }); };
        r.limit(1)
    }");
}

#[test]
#[ignore = "BUG: a relation built by a record literal is explicit (SEMANTICS 2.4), but it is reported as implicit when returned by a script lambda"]
fn explicit_projection_survives_a_script_lambda_call() {
    ok(r"query q() { let f = fn(n: int) -> schema::kv.map(\r -> { r.k }).limit(n); f(3) }");
}

#[test]
#[ignore = "BUG: explicit relations passed through a recursive helper are reported as implicit even though every return path is explicit (SEMANTICS 2.4)"]
fn explicit_projection_survives_a_recursive_helper() {
    ok(r#"
fn nest(q: rel { k: int }, n: int) -> rel { k: int } {
    if n == 0 { q } else { nest(q.limit(n), n - 1) }
}
query q() { nest(schema::kv.map(\r -> { r.k }), 3) }
"#);
}

#[test]
#[ignore = "BUG: `map(\\r -> proj(r))` inlines to a record literal, but is reported as an unprojected table scan (`map(proj)` works)"]
fn explicit_projection_survives_a_captured_callback_call() {
    ok(r"query q() { let proj = \r -> { k: r.k }; schema::kv.map(\r -> proj(r)) }");
}

// ---- Referenced schema footprint ----

#[test]
fn footprint_covers_joins_set_ops_and_modifications() {
    let out = ok(r#"
query q() {
    schema::users
        .left_join(schema::orders, \(u, o) -> u.id == o.user_id, \(u, o) -> { u.name, o.amount })
        .map(\r -> { r.name })
}
"#);
    assert_eq!(footprint(&out, "users"), ["id", "name"]);
    // The join projection reads `amount` even though a later `map` drops it.
    assert_eq!(footprint(&out, "orders"), ["amount", "user_id"]);

    let out = ok(r#"
modify m() { schema::items.filter(\i -> i.id == 1).update(\i -> i { stock: i.price }) }
modify d() { schema::kv.filter(\_ -> true).delete() }
modify n() { schema::price_feed.insert({ item_id: 1, new_price: 2, source: "s" }).returning(\p -> { p.item_id }) }
"#);
    assert_eq!(footprint(&out, "items"), ["id", "price", "stock"]);
    assert!(out.module.referenced_schema.get("kv").is_some());
    assert!(footprint(&out, "kv").is_empty());
    assert_eq!(
        footprint(&out, "price_feed"),
        ["item_id", "new_price", "source"]
    );

    // `distinct` semantics depend on every input column.
    let out = ok(r"query q() { schema::kv.distinct().map(\r -> { r.k }) }");
    assert_eq!(footprint(&out, "kv"), ["k", "v"]);
    // Tables only mentioned by `typeof` or unreachable functions are not referenced.
    let out = ok(
        "fn dead() { schema::users }\nfn h(q: typeof(schema::orders)) -> int { 1 }\nquery q() { 1 }",
    );
    assert!(out.module.referenced_schema.get("users").is_none());
    assert!(out.module.referenced_schema.get("orders").is_none());
}

#[test]
#[ignore = "BUG: columns read by a captured two-parameter updater are missing from the referenced schema (`price_feed.new_price`), so live schema verification cannot catch its removal"]
fn footprint_includes_columns_read_by_captured_pair_updater() {
    let out = ok(r#"
modify sync() {
    let upd = \(i, p): (
        { id: int, name: string, price: int, stock: Maybe<int>, label: string },
        { item_id: int, new_price: int, source: string },
    ) -> i { price: p.new_price };
    schema::items.update_from_join(
        schema::price_feed,
        \(i, p) -> i.id == p.item_id,
        \(i, p) -> upd(i, p),
    )
}
"#);
    assert_eq!(footprint(&out, "price_feed"), ["item_id", "new_price"]);
}

#[test]
#[ignore = "BUG: SEMANTICS 9.7 records only columns that are read, but calling a captured predicate as `p(u, o)` marks every column of both tables"]
fn footprint_of_captured_pair_predicate_is_precise() {
    let out = ok(r#"
query q() {
    let p = \(u, o) -> u.id == o.user_id;
    schema::users.inner_join(schema::orders, \(u, o) -> p(u, o), \(u, o) -> { u.name, o.amount })
}
"#);
    assert_eq!(footprint(&out, "users"), ["id", "name"]);
    assert_eq!(footprint(&out, "orders"), ["amount", "user_id"]);
}

// ---- match exhaustiveness ----

#[test]
fn exhaustiveness_over_products_and_nested_maybe() {
    ok(r#"
enum E { A, B(Maybe<bool>), C { x: bool, y: (bool, E2) } }
enum E2 { P, Q }
struct S { e: E2, f: bool }
fn t(a: bool, b: bool) -> int { match (a, b) { (true, _) => 1, (_, true) => 2, (false, false) => 3 } }
fn e(v: E) -> int {
    match v {
        E::A => 0,
        E::B(unknown) => 1,
        E::B(true | false) => 2,
        E::C { x: true, .. } => 3,
        E::C { x: false, y: (_, E2::P) } => 4,
        E::C { y: (true, E2::Q) | (false, _), .. } => 5,
    }
}
fn s(v: Maybe<S>) -> int {
    match v { unknown => 0, S { e: E2::P, .. } => 1, S { e: E2::Q, f } => if f { 2 } else { 3 } }
}
fn u(x: ()) -> int { match x { () => 1 } }
fn n(x: Maybe<int>) -> int { match x { 1 | unknown => 0, k => k } }
"#);
    let ne = "non-exhaustive";
    fails(
        "fn f(a: bool, b: bool) -> int { match (a, b) { (true, _) => 1, (_, true) => 2 } }",
        ne,
    );
    fails(
        "fn f(x: Maybe<bool>) -> int { match x { true => 1, false => 2 } }",
        ne,
    );
    fails(
        "fn f(x: Maybe<bool>) -> int { match x { unknown => 1, true => 2 } }",
        ne,
    );
    fails("fn f(x: int) -> int { match x { 0 => 1, 1 => 2 } }", ne);
    fails(
        "enum E { A, B(bool) }\nfn f(e: E) -> int { match e { E::A | E::B(true) => 1 } }",
        ne,
    );
    fails(
        "struct S { a: bool, b: bool }\nfn f(s: S) -> int { match s { S { a: true, .. } => 1, S { b: false, .. } => 2 } }",
        ne,
    );
    fails(
        "fn f(x: Maybe<int>) -> int { match x { unknown => 1, n if n > 0 => 2 } }",
        ne,
    );
    fails(
        "enum Never {}\nfn f(x: Maybe<Never>) -> int { match x {} }",
        ne,
    );
}

#[test]
fn pattern_errors_and_narrowing() {
    fails(
        "fn f(x: int) -> int { match x { unknown => 1, _ => 2 } }",
        "type mismatch",
    );
    fails(
        r#"fn f(x: int) -> int { match x { "a" => 1, _ => 2 } }"#,
        "type mismatch",
    );
    fails(
        "enum E { A(int) }\nfn f(e: E) -> int { match e { E::A(x, y) => 1 } }",
        "has 1 field",
    );
    fails(
        "fn f(p: (int, int)) -> int { match p { (a, b, c) => 1 } }",
        "3-tuple",
    );
    fails(
        "enum E { A }\nfn f(e: E) -> int { match e { E::Z => 1 } }",
        "unknown variant `E::Z`",
    );
    fails(
        "struct S { a: int, b: int }\nfn f(s: S) -> int { match s { S { a } => a } }",
        "misses field `b`",
    );
    fails(
        "fn f(x: Maybe<int>) -> int { match x { (a) | unknown => 1 } }",
        "same variables",
    );
    fails(
        "enum E { A(int), B(string) }\nfn f(e: E) { match e { E::A(x) | E::B(x) => { x; } } }",
        "incompatible type",
    );
    // Without an unguarded `unknown` arm first, the binding stays `Maybe<int>`.
    fails(
        "fn f(x: Maybe<int>) -> int { match x { n => n } }",
        "type mismatch",
    );
    // Pattern bindings are immutable.
    fails(
        "fn f(x: int) { match x { n => { n = 1; } } }",
        "immutable binding",
    );
}

#[test]
fn let_else_divergence_analysis() {
    ok(r#"
enum E { V { x: int }, W }
fn f(e: E, xs: List<Maybe<int>>) -> int {
    let E::V { x } = e else { return 0; };
    for m in xs {
        let 1 | 2 = m else { continue; };
        let _k = m else { break; };
    }
    let n = first(xs) else { return 5; };
    x + n
}
fn first(xs: List<Maybe<int>>) -> Maybe<int> { for x in xs { return x; } unknown }
"#);
    fails(
        "fn f(m: Maybe<int>, c: bool) -> int { let n = m else { if c { return 1; } }; n }",
        "must diverge",
    );
    fails(
        "fn f(m: Maybe<int>) -> int { let n = m else { while true { return 1; } }; n }",
        "must diverge",
    );
    fails(
        "fn f(m: Maybe<int>) -> int { let n = m else { return n; }; n }",
        "unknown identifier `n`",
    );
    fails(
        "fn f(m: Maybe<int>) { let _n = m else { break; }; }",
        "only allowed inside a loop",
    );
    // A lambda body starts a fresh loop context.
    fails(
        "fn f() { while true { let _g = fn() { break; }; } }",
        "only allowed inside a loop",
    );
}

#[test]
#[ignore = "BUG: matching payload variant `A(int)` with the unit pattern `E::A` should be a type error, but the exhaustiveness checker panics (index out of bounds in exhaust.rs)"]
fn unit_pattern_on_payload_variant_reports_an_error_instead_of_panicking() {
    fails(
        "enum E { A(int) }\nfn f(e: E) -> int { match e { E::A => 1 } }",
        "not a unit variant",
    );
}

#[test]
#[ignore = "BUG: SEMANTICS 5.2 allows a diverging `else` block to end in an all-branches-return `if` or an empty-enum `match`, but both fail with `cannot infer type`"]
fn let_else_accepts_diverging_if_and_empty_enum_match() {
    ok(
        "fn f(m: Maybe<int>, c: bool) -> int { let n = m else { if c { return 0; } else { return 1; } }; n }",
    );
    ok(
        "enum Never {}\nfn f(m: Maybe<int>, never: Never) -> int { let n = m else { match never {} }; n }",
    );
}

#[test]
#[ignore = "BUG: a refutable enum struct-variant pattern in a `for` loop (`for E::V { x } in xs`) is accepted; `let` and `fn` parameters reject it"]
fn refutable_variant_pattern_is_rejected_in_for_loops() {
    fails(
        "enum E { V { x: int }, W }\nfn f(e: E) { let E::V { x } = e; }",
        "refutable",
    );
    rejected(
        "enum E { V { x: int }, W }\nfn f(xs: List<E>) { for E::V { x } in xs { let _y = x; } }",
    );
}

#[test]
#[ignore = "BUG: a refutable enum struct-variant pattern in a script-lambda parameter (`fn(E::V { x }: E) -> x`) is accepted; `fn` declarations reject it"]
fn refutable_variant_pattern_is_rejected_in_lambda_params() {
    rejected("enum E { V { x: int }, W }\nfn f() { let _g = fn(E::V { x }: E) -> x; }");
}

// ---- Pointers and records ----

#[test]
fn pointer_rules() {
    ok(r#"
struct Node { val: int, next: Maybe<*Node> }
fn sum(n: *Node) -> int {
    let rest = match n.next { unknown => 0, p => sum(p) };
    n.val + rest
}
fn f() -> int {
    let tail = &Node { val: 1, next: unknown };
    var head = Node { val: 2, next: tail };
    let p = &head;
    p.val = 3;
    let v = &p.val;
    *v = 4;
    if p == tail || tail != &head { return sum(p); }
    sum(&*p)
}
"#);
    fails("fn f() { let p = &1; p = &2; }", "immutable binding");
    fails(
        "struct S { a: int }\nfn f() { let s = S { a: 1 }; s.a = 2; }",
        "immutable binding",
    );
    fails("fn f(x: int) -> int { *x }", "cannot dereference");
    fails(
        "fn f() { let _p = &schema::kv; let q = 1; let _r = &q; }",
        "immutable binding",
    );
    fails(
        "import schema::kv;\nfn f() { let _p = &kv; }",
        "imported table",
    );
    fails("fn f() { 1 = 2; }", "invalid assignment target");
}

#[test]
fn record_update_rules_in_queries() {
    ok(r#"
query q() -> rel { a: int, k: string, n: int } {
    schema::kv.map(\r -> { r.k, r.v }).map(\r -> r { k => a, v => k, n: r.k + 1 })
}
"#);
    let m = |u: &str| {
        format!(r"query q() {{ schema::kv.map(\r -> {{ r.k, r.v }}).map(\r -> r {{ {u} }}) }}")
    };
    fails(&m("-k, -k"), "duplicate removal");
    fails(&m("-k, k => z"), "both removed and renamed");
    fails(&m("k => a, k => b"), "duplicate rename");
    fails(&m("k => a, a: 1"), "duplicate target field `a`");
    fails(&m("k => v"), "would overwrite existing field");
    fails(&m("nope => a"), "unknown field `nope`");
    fails(
        r"query q() { schema::kv.map(\r -> { k: 1, r.k }) }",
        "duplicate field `k`",
    );
    // Overwriting a removed field, and renaming onto a removed one, are both legal.
    ok(&m("-v, k => v"));
    ok(&m("-v, v: 1"));
    fails("type R = { xs: List<int> };", "column type");
    fails("struct S { a: int }\ntype R = { s: S };", "column type");
}

// ---- Suites ----

#[test]
fn suite_materialization_and_fixture_resolution() {
    let plan = suite_ok(
        r#"
struct Page { rows: rel { k: int }, top: First<{ k: int }>, n: int }
query page() -> Page {
    let q = schema::kv.map(\r -> { r.k });
    Page { rows: q, top: q.first(), n: 1 }
}
modify wipe() { schema::kv.filter(\_ -> true).delete() }
modify wipe_rows() { schema::kv.filter(\_ -> true).delete().returning(\r -> { r.k }) }
suite one {
    db base { kv { { k: 1, v: "a" }, { v: "b", k: 1 + 1 } } }
    db child from base { kv { { k: 3, v: "c" } } }
    test materialized() using child {
        seed kv { { k: 9, v: "z" } };
        let p = page();
        assert_eq(p, Page { rows: [{ k: 1 }], top: unknown, n: 1 }, "msg");
        let Page { rows, top, .. } = p;
        for r in rows { assert(r.k > 0); }
        match top { unknown => (), t => assert_eq(t.k, 1) }
        let n: int = wipe();
        assert_bag_eq(wipe_rows(), [{ k: n }]);
        assert_err(page());
    }
}
suite two {
    import one::base as other;
    test cases(a: int, b: Maybe<string>) using other {
        assert_ne(a, 0);
        assert(is_unknown(b));
    } params { "x": (1, unknown), "y": (2, "s"), }
}
"#,
    );
    assert_eq!(plan.dbs.len(), 2);
    assert_eq!(plan.dbs[1].parent, Some(plan.dbs[0].id));
    assert_eq!(plan.suites[0].tests[0].db, Some(plan.dbs[1].id));
    assert_eq!(plan.suites[1].tests[0].db, Some(plan.dbs[0].id));
    assert_eq!(plan.suites[1].tests[0].cases.len(), 2);
}

#[test]
fn suite_errors() {
    let pre = "struct Page { rows: rel { k: int } }\nquery page() -> Page { Page { rows: schema::kv.map(\\r -> { r.k }) } }\nfn raw(p: Page) -> int { 1 }\nquery one(k: int) { k }\n";
    let t = |body: &str| format!("{pre}suite s {{ test t() {{ {body} }} }}");
    suite_fails(&t("raw(page());"), "type mismatch");
    suite_fails(&t("one();"), "expects 1 argument(s)");
    suite_fails(&t(r#"one("x");"#), "type mismatch");
    suite_fails(&t("assert();"), "expects 1 or 2");
    suite_fails(&t("assert(1);"), "expects `bool`");
    suite_fails(&t(r#"assert_eq(1, "x");"#), "type mismatch");
    suite_fails(&t("assert_eq(1, 1, 2);"), "message must be a string");
    suite_fails(&t("assert_bag_eq(1, 1);"), "expects two `List<T>`");
    suite_fails(
        &t("seed kv { { k: 1, k: 2, v: \"a\" } };"),
        "duplicate column",
    );
    suite_fails(&t("seed nope { {} };"), "unknown table `nope`");
    suite_fails(
        &t("schema::kv.map(\\r -> { r.k }).lock_for_update();"),
        "directly inside a `query`",
    );
    suite_fails(
        "suite s { db a { items { { name: \"n\", price: 1, label: \"x\" } } } }",
        "generated column",
    );
    suite_fails("suite s { db a {} db a {} }", "duplicate `db`");
    suite_fails("suite s {}\nsuite s {}", "duplicate `suite`");
    suite_fails("suite s { test t() {} test t() {} }", "duplicate `test`");
    suite_fails("suite s { test t() using nope {} }", "unknown test db");
    suite_fails("suite s { db a from a {} }", "cyclic `db ... from`");
    suite_fails(
        "suite s { test t(a: int, b: int) {} params { \"x\": 1 } }",
        "expected tuple of 2 argument(s)",
    );
    suite_fails(
        "suite s { test t(a: int) {} params {} }",
        "at least one case",
    );
}

#[test]
#[ignore = "BUG: SEMANTICS 8 allows struct literals against an expected materialized type, but inside a tuple `(Page { rows: [...] }, 1)` the literal is checked against raw `rel` fields"]
fn suite_materialized_struct_literal_inside_a_tuple() {
    suite_ok(
        r#"
struct Page { rows: rel { k: int } }
query pair() -> (Page, int) { (Page { rows: schema::kv.map(\r -> { r.k }) }, 1) }
suite s { test t() { assert_eq(pair(), (Page { rows: [{ k: 1 }] }, 1)); } }
"#,
    );
}

#[test]
#[ignore = "BUG: suites resolve local type aliases against the last-checked module's alias table; with an extra test file present, an alias in the entry suite panics (index out of bounds)"]
fn suite_type_aliases_survive_additional_test_files() {
    let entry =
        "type Num = int;\nsuite s { test t(n: Num) { assert(n > 0); } params { \"one\": 1 } }";
    let extras = vec![(vec!["other_test".to_string()], "fn noop() {}".to_string())];
    let res = compile_for_tests(entry, extras, &NoopModuleLoader, &catalog(), &MockDialect);
    assert!(res.is_ok(), "{}", render(&res));
}

#[test]
#[ignore = "BUG: a module-level `import schema::kv;` is visible throughout the module (SEMANTICS 2.1/2.2), but `kv` is an unknown identifier inside a suite test"]
fn suite_tests_see_module_level_table_imports() {
    suite_ok(
        "import schema::kv;\nsuite s { test t() { let q: typeof(kv) = kv; let _l = q.limit(1); } }",
    );
}

#[test]
#[ignore = "BUG (confirm spec): module aliases apply to multi-segment paths (SEMANTICS 2.3), but `import fixtures as fx;` then `using fx::s::base` is an unknown test db"]
fn suite_db_paths_resolve_module_aliases() {
    let l = modules(&[("fixtures", "suite s { db base {} }")]);
    let src =
        |p: &str| format!("import fixtures as fx;\nsuite t {{ test a() using {p}::s::base {{}} }}");
    let run = |s: &str| compile_for_tests(s, Vec::new(), &l, &catalog(), &MockDialect);
    let direct = run(&src("fixtures"));
    assert!(direct.is_ok(), "{}", render(&direct));
    let aliased = run(&src("fx"));
    assert!(aliased.is_ok(), "{}", render(&aliased));
}

// ---- Pretty printer ----

#[test]
fn pretty_roundtrip_tricky_expressions() {
    roundtrip(
        r#"
fn f() {
    let a = &(&x);
    let b = - -1 - -2;
    let c = !(!d) && !(a in xs);
    let e = (a ?? b) ?? c;
    let g = (1).x;
    let h = t.0.1 .2;
    let i = (fn(x) -> x)(1);
    let j = fn(x) -> { x };
    let k = fn() -> int { 1 };
    let l = (if a { 1 } else { 2 }) + 1;
    let n = ({ x }) else { return; };
    (*p).a = 1;
    *p.a = 2;
    if (Foo { a: 1 }) == x { } else if let E::A(1 | -2, (y,)) = z { }
    for (_, S { a: b, .. }) in [Foo { a }] { }
    match (Foo { a: 1 }) { Foo { .. } if x == Bar { b: 2 } => { } _ => (), }
    { (1 : int); }
    "\u{7}\u{0}\"\\é"
}
"#,
    );
}

#[test]
fn pretty_roundtrip_relations_types_and_suites() {
    roundtrip(
        r#"
import a::b::c as d;
/// Doc
///
///   indented
type T<A> = rel { a: A } { -a, b => c, d: Maybe<int> } ;
type F = fn(int, \(int, int) -> bool) -> fn() -> *Maybe<*int>;
/// S
struct S { /// field
    x: mod rel { a: int }, y: typeof(schema::users.limit(1)) }
query q() -> rel T<int> { -a } {
    schema::orders
        .window(sort(:a desc unknowns_last), partition(:b), range(@-1..=), \(a) -> a { x: 1 } { y: 2 })
        .filter(\r -> (if r.a { 1 } else { 2 }) == *p.x && r.b in *q.0.xs && (r {a: 1}).a == 1)
        .group_by(:a, \_ -> { r.a, b: -(-1), c: (unknown : Maybe<int>) })
        .on_conflict(:a, :b, \(e, x) -> e { v: x.v })
}
suite s {
    import m::s::d as e;
    db a from m::s::b { t { { x: 1 }, {} } u {} }
    test t(a: int, b: int) using a { seed t { { x: 1 } }; } params { "a \"q\"": (1, 2) }
}
"#,
    );
}

#[test]
fn formatting_keeps_every_comment_once() {
    let src = r#"// top
import schema::kv; // after import
struct S {
    // before field
    a: int, // after field
}
/* block
   two */
query q() { // open
    // lead
    let x = foo(/* inline */ 1); // trail
    if x { /* empty */ }
    match x {
        // arm
        1 => 2,
        _ => 3, // last arm
    }
    // end
}
suite s {
    // in suite
    db d { kv { /* rows */ } }
}
// eof"#;
    let once = format_source(src).unwrap();
    for c in lexer::lex_lossy(src).comments {
        assert_eq!(
            once.matches(c.text.as_str()).count(),
            1,
            "comment {:?} in:\n{once}",
            c.text
        );
    }
    assert_eq!(
        strip_spans(&parse(src).unwrap()),
        strip_spans(&parse(&once).unwrap())
    );
    assert_eq!(once, format_source(&once).unwrap());
}

#[test]
fn normalized_window_bounds_and_sort_defaults_in_ast() {
    let src = r"query q() { t.window(sort(:a desc), rows(@-0..=@+2), \r -> { n: count() }) }";
    let printed = format_source(src).unwrap();
    assert!(printed.contains("@..=@+2"), "{printed}");
    roundtrip(src);
}

// ---- Interface ----

#[test]
fn interface_includes_transitive_types_and_unnamed_params() {
    let out = ok(r#"
struct Leaf { x: int }
enum Mid<T> { One(T), Two { l: Leaf } }
struct Unused { y: int }
type Alias = Mid<Maybe<int>>;
query q((a, b): (int, int), m: List<Alias>) { a + b + len(m) }
"#);
    let names: Vec<_> = out
        .interface
        .structs
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["Leaf"]);
    assert_eq!(out.interface.enums[0].name, "Mid");
    let q = &out.interface.queries[0];
    assert_eq!(q.params[0].name, "arg0");
    assert!(matches!(&q.params[1].ty, InterfaceType::List { inner }
        if matches!(inner.as_ref(), InterfaceType::Enum { args, .. } if args.len() == 1)));
    // Formatting-only edits do not change the content hash.
    let a = ok("query q() { 1 + 2 }").interface.content_hash;
    assert_eq!(
        a,
        ok("query q()  {\n // c\n (1) + 2\n}")
            .interface
            .content_hash
    );
    assert_ne!(a, ok("query q() { 1 + 3 }").interface.content_hash);
}

#[test]
fn entry_point_parameter_and_return_restrictions() {
    fails("query q(r: { a: int }) { 1 }", "not allowed");
    fails(
        "struct S { f: fn(int) -> int }\nquery q(s: S) { 1 }",
        "not allowed",
    );
    fails("query q(r: rel { a: int }) { 1 }", "not allowed");
    fails(
        "modify m(p: List<*int>) { schema::kv.filter(\\r -> true).delete() }",
        "not allowed",
    );
    fails("modify m() { 1 }", "must return `mod int`");
    fails("query q() { [] }", "cannot infer type");
    fails(r"query q() { \r: { a: int } -> r.a }", "non-serializable");
    ok("query q() { }\nquery r() -> Maybe<List<(int, string)>> { unknown }");
}

#[test]
fn literal_ast_values_survive_parsing() {
    let p = parse("fn f() { match x { -5 => -0.5, _ => 1 - 2 } }").unwrap();
    let ast::Item::Fn(f) = &p.items[0] else {
        panic!()
    };
    let ast::ExprKind::Match { arms, .. } = &f.body.tail.as_ref().unwrap().kind else {
        panic!()
    };
    assert!(matches!(
        arms[0].pattern.kind,
        ast::PatternKind::Literal(Literal::Int(-5))
    ));
    assert!(matches!(
        arms[1].body.kind,
        ast::ExprKind::Binary { op: BinOp::Sub, .. }
    ));
}

use rpcql_compiler::infer::InfType;
use rpcql_compiler::pretty::format_source;
use rpcql_compiler::{SymbolKind, analyze};
use rpcql_core::{Catalog, MockDialect, ScalarType, TableSchema, Type};
use std::collections::BTreeMap;

fn sample_catalog() -> Catalog {
    let mut cols = BTreeMap::new();
    cols.insert("id".to_string(), Type::int());
    cols.insert("name".to_string(), Type::scalar("string"));
    let mut table = TableSchema::new("users", cols);
    table.doc = Some("Registered user accounts.".to_string());
    let mut cat = Catalog::new();
    cat.add_table(table);
    cat
}

#[test]
fn analyze_records_types_resolutions_and_references() {
    let src = "\
import schema::users;

/// Filter options.
struct Filter {
    min_id: int,
}

enum Order { Asc, Desc }

/// Helper increment.
fn bump(n: int) -> int { n + 1 }

query find_users(opts: Filter, order: Order) {
    let threshold = bump(opts.min_id);
    let _ = order;
    let _ = Order::Asc;
    users
        .filter(\\row -> row.id >= threshold && lower(row.name) == \"alice\")
        .map(\\row -> { id: row.id, name: row.name })
}
";
    let out = analyze(src, &sample_catalog(), &MockDialect);
    assert!(out.diagnostics.is_empty(), "diags: {:?}", out.diagnostics);
    assert!(out.module.is_some());

    // Table import resolution.
    let imp_off = src.find("users;").unwrap() + 1;
    let (_, sym) = out.semantics.symbol_at(imp_off).expect("table import sym");
    assert_eq!(sym.kind, SymbolKind::Table);
    assert_eq!(sym.name, "users");
    assert_eq!(sym.doc.as_deref(), Some("Registered user accounts."));

    // Function reference and doc.
    let bump_call = src.find("bump(opts").unwrap() + 1;
    let (_, fn_sym) = out.semantics.symbol_at(bump_call).expect("fn sym");
    assert_eq!(fn_sym.kind, SymbolKind::Function);
    assert_eq!(fn_sym.doc.as_deref(), Some("Helper increment."));
    assert_eq!(out.semantics.references_to(fn_sym).len(), 2);

    // Local definition + captured reference inside qexpr.
    let thresh_use = src.find(">= threshold").unwrap() + 4;
    let (_, local_sym) = out.semantics.symbol_at(thresh_use).expect("local sym");
    assert_eq!(local_sym.kind, SymbolKind::Local);
    assert_eq!(local_sym.name, "threshold");
    assert_eq!(out.semantics.references_to(local_sym).len(), 2);
    let (_, thresh_ty) = out.semantics.type_at(thresh_use).expect("local type");
    assert_eq!(thresh_ty, &InfType::Scalar(ScalarType::int()));

    // Struct type + field resolution.
    let field_use = src.find("opts.min_id").unwrap() + 6;
    let (_, field_sym) = out.semantics.symbol_at(field_use).expect("field sym");
    assert_eq!(field_sym.kind, SymbolKind::StructField);
    assert_eq!(field_sym.owner.as_deref(), Some("Filter"));

    // Enum variant resolution.
    let var_use = src.find("Order::Asc").unwrap() + 8;
    let (_, var_sym) = out.semantics.symbol_at(var_use).expect("variant sym");
    assert_eq!(var_sym.kind, SymbolKind::EnumVariant);
    assert_eq!(var_sym.owner.as_deref(), Some("Order"));

    // Row param + column + dialect function inside qexpr.
    let row_name = src.find("row.name").unwrap() + 5;
    let (_, col_sym) = out.semantics.symbol_at(row_name).expect("col sym");
    assert_eq!(col_sym.kind, SymbolKind::Column);
    let (_, col_ty) = out.semantics.type_at(row_name).expect("col ty");
    assert_eq!(col_ty, &InfType::scalar("string"));

    let lower_off = src.find("lower(").unwrap() + 2;
    let (_, dfn_sym) = out.semantics.symbol_at(lower_off).expect("dialect fn sym");
    assert_eq!(dfn_sym.kind, SymbolKind::DialectFn);
    assert_eq!(dfn_sym.owner.as_deref(), Some("mock"));

    // Scalar type resolution.
    let int_off = src.find("min_id: int").unwrap() + 9;
    let (_, scalar_sym) = out.semantics.symbol_at(int_off).expect("scalar sym");
    assert_eq!(scalar_sym.kind, SymbolKind::ScalarType);
}

#[test]
fn analyze_preserves_partial_results_and_dot_completions_on_error() {
    let src = "\
import schema::users;

struct Opts { limit: int }

query broken_script(opts: Opts) {
    let bad = opts.;
    users.map(\\row -> { id: row.id })
}

query broken_qexpr() {
    users.filter(\\row -> row. == 1).map(\\row -> { id: row.id })
}
";
    let out = analyze(src, &sample_catalog(), &MockDialect);
    assert!(!out.diagnostics.is_empty());
    assert!(out.module.is_none());
    assert_eq!(out.program.items.len(), 4);

    // No duplicate "unknown field ``" errors for incomplete dot accesses.
    for d in &out.diagnostics {
        assert!(
            !d.message.contains("unknown field ``"),
            "unexpected duplicate diagnostic: {}",
            d.message
        );
    }

    let script_dot = src.find("opts.;").unwrap() + "opts.".len();
    let script_dc = out
        .semantics
        .dot_completion_at(script_dot)
        .expect("script dot completion");
    assert!(!script_dc.in_query_expr);
    assert!(matches!(&script_dc.receiver_type, InfType::Struct { name, .. } if name == "Opts"));

    let q_dot = src.find("row. ==").unwrap() + "row.".len();
    let q_dc = out
        .semantics
        .dot_completion_at(q_dot)
        .expect("qexpr dot completion");
    assert!(q_dc.in_query_expr);
    assert!(matches!(&q_dc.receiver_type, InfType::Record(fs) if fs.contains_key("id")));
}

#[test]
fn format_source_preserves_doc_and_non_doc_comments() {
    let src = "\
// Top-level leading comment
import schema::users;

/* Block comment before query */
/// Query doc comment.
query all_users() {
    // Inside block
    users.map(\\r -> { id: r.id })
    // Trailing inside block
}
// Trailing EOF comment
";
    let formatted = format_source(src).expect("format_source should succeed");
    assert!(formatted.contains("// Top-level leading comment"), "{formatted}");
    assert!(formatted.contains("/* Block comment before query */"), "{formatted}");
    assert!(formatted.contains("/// Query doc comment."), "{formatted}");
    assert!(formatted.contains("// Inside block"), "{formatted}");
    assert!(formatted.contains("// Trailing inside block"), "{formatted}");
    assert!(formatted.contains("// Trailing EOF comment"), "{formatted}");
}

use rpcql_core::{
    Catalog, Dialect, LineIndex, MockDialect, find_ddl_symbol_span, load_catalog_from_json,
};

#[test]
fn line_index_handles_utf8_and_utf16_surrogate_pairs() {
    // '🦀' is 4 UTF-8 bytes and 2 UTF-16 code units.
    let src = "let a = \"🦀\";\nlet b = 1;";
    let idx = LineIndex::new(src);
    assert_eq!(idx.line_count(), 2);

    let after_crab = src.find("\";").unwrap();
    assert_eq!(idx.line_col_utf8(src, after_crab), (0, 10));
    assert_eq!(idx.line_col_utf16(src, after_crab), (0, 11));
    assert_eq!(idx.offset_from_utf16(src, 0, 11), after_crab);

    let b_off = src.find("b =").unwrap();
    assert_eq!(idx.line_col_utf16(src, b_off), (1, 4));
    assert_eq!(idx.offset_from_utf16(src, 1, 4), b_off);
}

#[test]
fn find_ddl_symbol_span_handles_quotes_comments_and_constraints() {
    let ddl = "\
-- CREATE TABLE fake (id INT);
CREATE TABLE IF NOT EXISTS public.\"users\" (
    /* comment with name */
    id BIGINT PRIMARY KEY,
    `condition` VARCHAR(32) NOT NULL DEFAULT 'CREATE TABLE nope',
    UNIQUE (id, `condition`)
);
";
    let t_span = find_ddl_symbol_span(ddl, "users", None).expect("table span");
    assert_eq!(&ddl[t_span.start..t_span.end], "\"users\"");

    let c_span = find_ddl_symbol_span(ddl, "users", Some("condition")).expect("col span");
    assert_eq!(&ddl[c_span.start..c_span.end], "`condition`");

    assert!(find_ddl_symbol_span(ddl, "fake", None).is_none());
    assert!(find_ddl_symbol_span(ddl, "nope", None).is_none());
    assert!(find_ddl_symbol_span(ddl, "users", Some("unique")).is_none());
}

#[test]
fn load_catalog_from_json_validates_format_version() {
    let cat = Catalog::new();
    let json = serde_json::to_string(&cat).unwrap();
    assert_eq!(load_catalog_from_json(&json).unwrap(), cat);

    let bad = r#"{"format_version": 999, "tables": {}}"#;
    assert!(load_catalog_from_json(bad).is_err());
}

#[test]
fn mock_dialect_introspection_matches_lookups() {
    let d = MockDialect;
    for &ty in d.scalar_types() {
        assert!(d.is_scalar(ty), "missing scalar {ty}");
    }
    for &fn_name in d.scalar_fn_names() {
        assert!(d.scalar_fn_sig(fn_name).is_some(), "missing fn {fn_name}");
    }
    assert_eq!(d.scalar_fns().len(), d.scalar_fn_names().len());
}

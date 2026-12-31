use rpcql_compiler::{MemoryModuleLoader, analyze_with_loader, compile_with_loader};
use rpcql_core::{Catalog, MockDialect, TableSchema, Type};
use std::collections::BTreeMap;

fn test_catalog() -> Catalog {
    let mut cols = BTreeMap::new();
    cols.insert("id".to_string(), Type::int());
    cols.insert("name".to_string(), Type::scalar("string"));
    cols.insert("price".to_string(), Type::int());
    let mut cat = Catalog::new();
    cat.add_table(TableSchema::new("items", cols));
    cat
}

#[test]
fn module_import_symbol_import_alias_and_inline_qualified() {
    let cat = test_catalog();
    let loader = MemoryModuleLoader::new()
        .with_module(
            ["common"],
            r#"
            struct Filter {
                min_price: int,
            }
            enum SortOrder {
                Asc,
                Desc,
            }
            fn min_floor(x: int) -> int {
                if x < 0 { 0 } else { x }
            }
            "#,
        )
        .with_module(
            ["sub", "helpers"],
            r#"
            fn bonus() -> int { 10 }
            "#,
        )
        .with_module(
            ["inventory"],
            r#"
            import schema::items;
            import common::Filter;
            import common::SortOrder as Order;

            query list_items(f: Filter, order: Order) {
                let floor = common::min_floor(f.min_price) + sub::helpers::bonus();
                let base = items
                    .filter(\r -> r.price >= floor)
                    .map(\r -> { id: r.id, name: r.name });
                match order {
                    Order::Asc => base.sort(:name asc),
                    common::SortOrder::Desc => base.sort(:name desc),
                }
            }
            "#,
        );

    let entry = r#"
        import inventory;
    "#;

    let out = compile_with_loader(entry, &loader, &cat, &MockDialect)
        .expect("multi-module compile should succeed");
    assert_eq!(out.interface.queries.len(), 1);
    let q = &out.interface.queries[0];
    assert_eq!(q.module, vec!["inventory"]);
    assert_eq!(q.name, "list_items");
    assert_eq!(q.runtime_name(), "inventory::list_items");
    assert_eq!(q.pg_fn_name(), "inventory__list_items");
    assert_eq!(out.module.queries[0].name, "inventory::list_items");
    assert_eq!(out.module.queries[0].module, vec!["inventory"]);
    assert_eq!(out.interface.structs[0].module, vec!["common"]);
    assert_eq!(out.interface.enums[0].module, vec!["common"]);
}

#[test]
fn flat_import_and_non_transitive_exports() {
    let cat = test_catalog();
    let loader = MemoryModuleLoader::new()
        .with_module(
            ["leaf"],
            r#"
            import schema::items;
            query hidden_leaf() {
                items.map(\r -> { id: r.id })
            }
            "#,
        )
        .with_module(
            ["mid"],
            r#"
            import schema::items;
            import leaf;
            query mid_q() {
                items.map(\r -> { id: r.id })
            }
            "#,
        )
        .with_module(
            ["direct"],
            r#"
            import schema::items;
            query promoted() {
                items.map(\r -> { id: r.id })
            }
            "#,
        );

    let entry = r#"
        import mid as m;
        import direct::promoted as top_promoted;
    "#;

    let out = compile_with_loader(entry, &loader, &cat, &MockDialect).unwrap();
    let names: Vec<(Vec<String>, String)> = out
        .interface
        .queries
        .iter()
        .map(|q| (q.module.clone(), q.name.clone()))
        .collect();
    assert_eq!(
        names,
        vec![
            (vec![], "top_promoted".to_string()),
            (vec!["m".to_string()], "mid_q".to_string()),
        ]
    );
}

#[test]
fn parent_and_submodule_coexist() {
    let cat = test_catalog();
    let loader = MemoryModuleLoader::new()
        .with_module(["a"], "fn from_parent() -> int { 1 }")
        .with_module(["a", "b"], "fn from_child() -> int { 2 }");
    let entry = r#"
        import schema::items;
        import a;
        import a::b;
        query sum_q() {
            let total = a::from_parent() + b::from_child();
            items.filter(\r -> r.id == total).map(\r -> { id: r.id })
        }
    "#;
    let out = compile_with_loader(entry, &loader, &cat, &MockDialect).unwrap();
    assert_eq!(out.interface.queries.len(), 1);
}

#[test]
fn rejects_cycles_schema_file_wildcards_block_imports_and_duplicate_exports() {
    let cat = test_catalog();

    // Circular import
    let cyclic = MemoryModuleLoader::new()
        .with_module(["a"], "import b; fn fa() -> int { 1 }")
        .with_module(["b"], "import a; fn fb() -> int { 2 }");
    let err = compile_with_loader("import a;", &cyclic, &cat, &MockDialect).unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("circular")),
        "expected cycle error, got: {err:?}"
    );

    // Reserved schema.rpcql
    let schema_mod = MemoryModuleLoader::new().with_module(["schema"], "fn x() -> int { 1 }");
    let err = compile_with_loader("", &schema_mod, &cat, &MockDialect).unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("reserved")),
        "expected reserved schema error, got: {err:?}"
    );

    // Wildcard import on non-schema module
    let loader = MemoryModuleLoader::new().with_module(["a"], "fn x() -> int { 1 }");
    let err = compile_with_loader("import a::*;", &loader, &cat, &MockDialect).unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("wildcard")),
        "expected wildcard error, got: {err:?}"
    );

    // Block-level module import
    let entry = r#"
        fn bad() -> int {
            import a;
            1
        }
    "#;
    let err = compile_with_loader(entry, &loader, &cat, &MockDialect).unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("top level")),
        "expected top-level error, got: {err:?}"
    );

    // Duplicate export of same entrypoint
    let dup = MemoryModuleLoader::new().with_module(
        ["inv"],
        r#"
        import schema::items;
        query q() { items.map(\r -> { id: r.id }) }
        "#,
    );
    let err = compile_with_loader("import inv;\nimport inv::q;", &dup, &cat, &MockDialect)
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.message.contains("already exported")),
        "expected already-exported error, got: {err:?}"
    );
}

#[test]
fn analyze_with_loader_records_cross_file_symbol_module() {
    let cat = test_catalog();
    let loader = MemoryModuleLoader::new().with_module(["common"], "fn helper() -> int { 42 }");
    let src = "fn caller() -> int { common::helper() }";
    let out = analyze_with_loader(vec![], src, &loader, &cat, &MockDialect);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let offset = src.find("helper").unwrap();
    let (_, sym) = out.semantics.symbol_at(offset).expect("symbol at helper");
    assert_eq!(sym.module, Some(vec!["common".to_string()]));
    assert!(sym.def_span.is_some());
}

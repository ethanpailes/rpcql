use rpcql_core::{CompiledModule, InterfaceSchema, FORMAT_VERSION};
use std::fs;
use std::process::Command;

#[test]
fn rpcqlc_compiles_ddl_and_emits_interface_and_module() {
    let dir = std::env::temp_dir().join(format!("rpcql_cli_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let ddl_path = dir.join("schema.sql");
    let src_path = dir.join("queries.rpcql");
    let iface_path = dir.join("interface.json");
    let mod_path = dir.join("module.rpcqlc");

    fs::write(
        &ddl_path,
        "CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL);",
    )
    .unwrap();
    fs::write(
        &src_path,
        r#"
import schema::items;

/// Fetch a single item by id.
query get_item(id: int) {
    items.filter(\i -> i.id == id).map(\i -> { id: i.id, title: i.title })
}
"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_rpcqlc");
    let status = Command::new(bin)
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "sqlite",
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--interface-out",
            iface_path.to_str().unwrap(),
            "--module-out",
            mod_path.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let iface: InterfaceSchema =
        serde_json::from_str(&fs::read_to_string(&iface_path).unwrap()).unwrap();
    assert_eq!(iface.format_version, FORMAT_VERSION);
    assert_eq!(iface.dialect, "sqlite");
    assert_eq!(iface.queries.len(), 1);
    assert_eq!(iface.queries[0].name, "get_item");
    assert_eq!(
        iface.queries[0].doc.as_deref(),
        Some("Fetch a single item by id.")
    );

    let module: CompiledModule =
        serde_json::from_str(&fs::read_to_string(&mod_path).unwrap()).unwrap();
    assert_eq!(module.format_version, FORMAT_VERSION);
    assert_eq!(module.dialect, "sqlite");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rpcqlc_compiles_postgres_ddl_and_emits_sql_wrappers() {
    let dir = std::env::temp_dir().join(format!("rpcql_cli_pg_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let ddl_path = dir.join("schema.sql");
    let src_path = dir.join("queries.rpcql");
    let iface_path = dir.join("interface.json");
    let mod_path = dir.join("module.rpcqlc");
    let sql_path = dir.join("wrappers.sql");

    fs::write(
        &ddl_path,
        r#"
CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL
);
ALTER TABLE items ADD COLUMN archived BOOLEAN NOT NULL DEFAULT false;
"#,
    )
    .unwrap();
    fs::write(
        &src_path,
        r#"
import schema::items;

/// Fetch active items by ids.
query get_items(ids: List<int>) {
    items.filter(\i -> !i.archived && i.id in ids).map(\i -> { id: i.id })
}
"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_rpcqlc");
    let status = Command::new(bin)
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--interface-out",
            iface_path.to_str().unwrap(),
            "--module-out",
            mod_path.to_str().unwrap(),
            "--pg-sql-out",
            sql_path.to_str().unwrap(),
            "--module-name",
            "catalog_mod",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let iface: InterfaceSchema =
        serde_json::from_str(&fs::read_to_string(&iface_path).unwrap()).unwrap();
    assert_eq!(iface.format_version, FORMAT_VERSION);
    assert_eq!(iface.dialect, "postgres");
    assert_eq!(iface.queries.len(), 1);
    assert_eq!(iface.queries[0].name, "get_items");

    let module: CompiledModule =
        serde_json::from_str(&fs::read_to_string(&mod_path).unwrap()).unwrap();
    assert_eq!(module.dialect, "postgres");
    let items_tbl = module.schema.get("items").unwrap();
    assert_eq!(items_tbl.columns.get("archived"), Some(&rpcql_core::Type::bool()));
    let ref_tbl = module.referenced_schema.get("items").unwrap();
    assert!(ref_tbl.columns.contains_key("id"));
    assert!(ref_tbl.columns.contains_key("archived"));
    assert!(!ref_tbl.columns.contains_key("title"));

    let wrappers = fs::read_to_string(&sql_path).unwrap();
    assert!(wrappers.contains("INSERT INTO rpcql.modules"));
    assert!(wrappers.contains("'catalog_mod'"));
    assert!(wrappers.contains("CREATE OR REPLACE FUNCTION rpcql.\"get_items\"(\"ids\" BIGINT[])"));

    // `--pg-versioned` places wrapper functions in `rpcql_<hash12>`.
    let ver_sql_path = dir.join("wrappers_versioned.sql");
    let ver_status = Command::new(bin)
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--pg-sql-out",
            ver_sql_path.to_str().unwrap(),
            "--pg-versioned",
        ])
        .status()
        .unwrap();
    assert!(ver_status.success());
    let hash = module.content_hash().unwrap();
    let ver_sql = fs::read_to_string(&ver_sql_path).unwrap();
    let ver_schema = format!("rpcql_{}", &hash[..12]);
    assert!(ver_sql.contains(&format!("CREATE SCHEMA IF NOT EXISTS \"{ver_schema}\";")));
    assert!(ver_sql.contains(&format!("\"{ver_schema}\".\"get_items\"")));

    // `--schema-json` rejects mismatched `format_version`.
    let bad_schema = dir.join("bad_schema.json");
    fs::write(&bad_schema, r#"{"format_version": 999, "tables": {}}"#).unwrap();
    let bad_ver = Command::new(bin)
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "postgres",
            "--schema-json",
            bad_schema.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_ver.status.success());

    // `--pg-sql-out` must be rejected when targeting sqlite.
    let bad = Command::new(bin)
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "--dialect",
            "sqlite",
            "--ddl",
            ddl_path.to_str().unwrap(),
            "--pg-sql-out",
            sql_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());

    let _ = fs::remove_dir_all(&dir);
}

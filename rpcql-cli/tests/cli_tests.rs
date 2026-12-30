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
import table items;

/// Fetch a single item by id.
query get_item(id: int) {
    items.filter(\i -> i.id == id)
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

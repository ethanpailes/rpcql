use rpcql_core::{Catalog, CompiledModule, SchemaMismatchError, TableSchema, Type};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// SQL query against MySQL / MariaDB `information_schema.columns` to introspect all columns
/// of the currently selected database (`DATABASE()`).
///
/// Note: on MariaDB, `JSON` columns are stored as `LONGTEXT` with a `json_valid(...)` check
/// constraint, so `data_type` is reported as `longtext` rather than `json`.
pub const MYSQL_INTROSPECT_SQL: &str = "\
SELECT \
    LOWER(table_name) AS `table`, \
    LOWER(column_name) AS `column`, \
    LOWER(data_type) AS `data_type`, \
    LOWER(column_type) AS `column_type`, \
    (is_nullable = 'NO') AS `not_null` \
FROM information_schema.columns \
WHERE table_schema = DATABASE() \
ORDER BY table_name, ordinal_position";

/// One row returned by [`MYSQL_INTROSPECT_SQL`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MysqlColumnInfo {
    pub table: String,
    pub column: String,
    pub data_type: String,
    pub column_type: String,
    pub not_null: bool,
}

/// Maps MySQL `data_type` and `column_type` (e.g. `tinyint` + `tinyint(1)`) to an `rpcql` `Type`.
/// Shared between the offline DDL interpreter and live catalog introspection.
pub(crate) fn map_mysql_type_name(data_type: &str, column_type: &str) -> Type {
    let dt = data_type.trim().to_ascii_lowercase();
    let ct = column_type.trim().to_ascii_lowercase();
    if dt == "tinyint" && (ct == "tinyint(1)" || ct.starts_with("tinyint(1) ")) {
        return Type::bool();
    }
    match dt.as_str() {
        "bool" | "boolean" => Type::bool(),
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bit" | "year" => {
            Type::int()
        }
        "float" | "double" | "double precision" | "real" => Type::scalar("float8"),
        "decimal" | "numeric" | "dec" | "fixed" => Type::scalar("numeric"),
        "char" | "varchar" | "nchar" | "nvarchar" | "tinytext" | "text" | "mediumtext"
        | "longtext" | "enum" | "set" => Type::scalar("text"),
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => {
            Type::scalar("blob")
        }
        "datetime" => Type::scalar("datetime"),
        "timestamp" => Type::scalar("timestamp"),
        "date" => Type::scalar("date"),
        "time" => Type::scalar("time"),
        "json" => Type::scalar("json"),
        other => Type::scalar(other),
    }
}

/// Converts rows returned by [`MYSQL_INTROSPECT_SQL`] into an `rpcql` [`Catalog`].
pub fn catalog_from_mysql_columns(rows: &[MysqlColumnInfo]) -> Catalog {
    let mut grouped: BTreeMap<String, BTreeMap<String, Type>> = BTreeMap::new();
    for row in rows {
        let base = map_mysql_type_name(&row.data_type, &row.column_type);
        let ty = if row.not_null {
            base
        } else {
            Type::maybe(base)
        };
        grouped
            .entry(row.table.to_ascii_lowercase())
            .or_default()
            .insert(row.column.to_ascii_lowercase(), ty);
    }
    let mut catalog = Catalog::new();
    for (name, columns) in grouped {
        catalog.add_table(TableSchema::new(name, columns));
    }
    catalog
}

/// Verifies a compile-time `expected` catalog compatibly against introspected MySQL columns
/// (ignoring extra columns and allowing `Maybe<T>` -> `T`).
pub fn verify_mysql_schema(
    expected: &Catalog,
    actual_rows: &[MysqlColumnInfo],
) -> Result<(), SchemaMismatchError> {
    let actual = catalog_from_mysql_columns(actual_rows);
    expected.verify_against(&actual)
}

/// Verifies `module.referenced_schema` compatibly against introspected MySQL columns.
pub fn verify_module_mysql_schema(
    module: &CompiledModule,
    actual_rows: &[MysqlColumnInfo],
) -> Result<(), SchemaMismatchError> {
    verify_mysql_schema(&module.referenced_schema, actual_rows)
}

/// Attaches a diagnostic note summarizing additional incompatibilities found in the full
/// compile-time `schema` when a referenced-schema check fails.
pub fn attach_full_schema_hint(
    err: &mut SchemaMismatchError,
    full_schema: &Catalog,
    full_actual_rows: &[MysqlColumnInfo],
) {
    let actual = catalog_from_mysql_columns(full_actual_rows);
    let full_diffs = full_schema.diff(&actual);
    let extra = full_diffs
        .iter()
        .filter(|m| !err.mismatches.contains(m))
        .count();
    if extra > 0 {
        err.note = Some(format!(
            "full inferred schema also has {extra} additional difference{} against the live database (possible DDL/engine misalignment)",
            if extra == 1 { "" } else { "s" }
        ));
    }
}

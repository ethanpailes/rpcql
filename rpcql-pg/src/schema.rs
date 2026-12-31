use rpcql_core::{Catalog, CompiledModule, SchemaMismatchError, TableSchema, Type};
use std::collections::BTreeMap;

/// SQL query against PostgreSQL system catalogs to introspect the visible columns of the
/// requested tables (`$1` is `text[]` of table names).
///
/// Uses `pg_catalog` rather than `information_schema` so column metadata stays visible
/// regardless of table ownership, `typtype = 'e'` is exposed directly for enums, and
/// `pg_table_is_visible` respects the active `search_path`.
pub const PG_INTROSPECT_SQL: &str = "\
SELECT \
    c.relname::text AS table_name, \
    a.attname::text AS column_name, \
    t.typname::text AS type_name, \
    (t.typtype = 'e') AS is_enum, \
    a.attnotnull AS not_null \
FROM pg_catalog.pg_class c \
JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
WHERE c.relname = ANY($1) \
  AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
  AND pg_catalog.pg_table_is_visible(c.oid) \
  AND a.attnum > 0 \
  AND NOT a.attisdropped \
ORDER BY c.relname, a.attnum";

/// One row returned by [`PG_INTROSPECT_SQL`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgColumnInfo {
    pub table: String,
    pub column: String,
    /// Canonical `pg_type.typname` (e.g. `int8`, `text`, `timestamptz`, or an enum name).
    pub type_name: String,
    pub is_enum: bool,
    pub not_null: bool,
}

/// Maps a lowercase PostgreSQL type name (`pg_type.typname` or custom DDL type) to an `rpcql` `Type`.
/// Shared between the offline DDL interpreter and live catalog introspection so both stay aligned.
pub(crate) fn map_pg_type_name(name: &str, is_enum: bool) -> Type {
    if is_enum {
        return Type::scalar("text");
    }
    if let Some(elem) = name.strip_prefix('_').filter(|e| !e.is_empty()) {
        if let Type::Scalar(s) = map_pg_base_type_name(elem) {
            return Type::scalar(format!("{}[]", s.as_str()));
        }
    }
    map_pg_base_type_name(name)
}

fn map_pg_base_type_name(name: &str) -> Type {
    match name {
        "bool" | "boolean" => Type::bool(),
        "int2" | "int4" | "int8" | "smallint" | "integer" | "int" | "bigint" => Type::int(),
        "float4" | "float8" | "real" | "double precision" => Type::scalar("float8"),
        "numeric" | "decimal" | "money" => Type::scalar("numeric"),
        "text" | "varchar" | "bpchar" | "char" | "citext" | "name" => Type::scalar("text"),
        "bytea" => Type::scalar("bytea"),
        "uuid" => Type::scalar("uuid"),
        "date" => Type::scalar("date"),
        "time" | "timetz" => Type::scalar("time"),
        "timestamp" => Type::scalar("timestamp"),
        "timestamptz" => Type::scalar("timestamptz"),
        "interval" => Type::scalar("interval"),
        "json" => Type::scalar("json"),
        "jsonb" => Type::scalar("jsonb"),
        "inet" => Type::scalar("inet"),
        other => Type::scalar(other),
    }
}

/// Converts rows returned by [`PG_INTROSPECT_SQL`] into an `rpcql` [`Catalog`].
pub fn catalog_from_pg_columns(rows: &[PgColumnInfo]) -> Catalog {
    let mut grouped: BTreeMap<String, BTreeMap<String, Type>> = BTreeMap::new();
    for row in rows {
        let base = map_pg_type_name(&row.type_name.to_ascii_lowercase(), row.is_enum);
        let ty = if row.not_null {
            base
        } else {
            Type::maybe(base)
        };
        grouped
            .entry(row.table.clone())
            .or_default()
            .insert(row.column.clone(), ty);
    }
    let mut catalog = Catalog::new();
    for (name, columns) in grouped {
        catalog.add_table(TableSchema::new(name, columns));
    }
    catalog
}

/// Verifies a compile-time `expected` catalog compatibly against introspected PostgreSQL columns
/// (ignoring extra columns and allowing `Maybe<T>` -> `T`).
pub fn verify_pg_schema(
    expected: &Catalog,
    actual_rows: &[PgColumnInfo],
) -> Result<(), SchemaMismatchError> {
    let actual = catalog_from_pg_columns(actual_rows);
    expected.verify_against(&actual)
}

/// Verifies `module.referenced_schema` compatibly against introspected PostgreSQL columns.
pub fn verify_module_pg_schema(
    module: &CompiledModule,
    actual_rows: &[PgColumnInfo],
) -> Result<(), SchemaMismatchError> {
    verify_pg_schema(&module.referenced_schema, actual_rows)
}

/// Attaches a diagnostic note summarizing additional incompatibilities found in the full
/// compile-time `schema` when a referenced-schema check fails (helping spot DDL-interpreter /
/// engine misalignment).
pub fn attach_full_schema_hint(
    err: &mut SchemaMismatchError,
    full_schema: &Catalog,
    full_actual_rows: &[PgColumnInfo],
) {
    let actual = catalog_from_pg_columns(full_actual_rows);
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

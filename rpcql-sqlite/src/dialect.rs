use crate::sql;
use rpcql_core::{
    Catalog, Dialect, DialectError, FnSig, ModPlan, ParamShape, RelGraph, ScalarType, SqlQuery,
    TableSchema, Type,
};
use std::collections::{BTreeMap, BTreeSet};

/// SQLite compile-time dialect (`bool`, `int`, `real`, `text`, `blob`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteDialect;

impl Dialect for SqliteDialect {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn is_scalar(&self, name: &str) -> bool {
        self.scalar_types().contains(&name)
    }

    fn capabilities(&self) -> rpcql_core::Capabilities {
        rpcql_core::Capabilities {
            row_locking: false,
            row_lock_share_modifiers: false,
            row_lock_outer_join: false,
            ..rpcql_core::Capabilities::default()
        }
    }

    fn scalar_types(&self) -> Vec<&str> {
        vec!["bool", "int", "real", "text", "blob"]
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool {
        matches!(ty.as_str(), "int" | "real")
    }

    fn is_orderable(&self, ty: &ScalarType) -> bool {
        self.is_scalar(ty.as_str())
    }

    fn is_equatable(&self, ty: &ScalarType) -> bool {
        self.is_scalar(ty.as_str())
    }

    fn float_literal_type(&self) -> ScalarType {
        ScalarType::new("real")
    }

    fn string_literal_type(&self) -> ScalarType {
        ScalarType::new("text")
    }

    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        if self.is_numeric(ty) {
            Some(ScalarType::new("real"))
        } else {
            None
        }
    }

    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        let text = Type::scalar("text");
        let int = Type::int();
        let real = Type::scalar("real");
        let bool_t = Type::bool();
        match name {
            "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "hex" => Some(FnSig {
                params: vec![text.clone()],
                ret: text,
            }),
            "length" | "unicode" => Some(FnSig {
                params: vec![text],
                ret: int,
            }),
            "instr" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: int,
            }),
            "like" | "glob" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: bool_t,
            }),
            "replace" => Some(FnSig {
                params: vec![text.clone(), text.clone(), text.clone()],
                ret: text,
            }),
            "substr" => Some(FnSig {
                params: vec![text.clone(), int.clone(), int],
                ret: text,
            }),
            "abs" => Some(FnSig {
                params: vec![int.clone()],
                ret: int,
            }),
            "round" => Some(FnSig {
                params: vec![real.clone()],
                ret: real,
            }),
            _ => None,
        }
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        vec![
            "lower", "upper", "trim", "ltrim", "rtrim", "hex", "length", "unicode", "instr",
            "like", "glob", "replace", "substr", "abs", "round",
        ]
    }

    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError> {
        let conn = rusqlite::Connection::open_in_memory()
            .map_err(|e| DialectError(format!("failed to open in-memory sqlite: {e}")))?;
        conn.execute_batch(ddl)
            .map_err(|e| DialectError(format!("failed to execute sqlite DDL: {e}")))?;
        introspect_connection(&conn)
    }

    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        sql::lower(graph, param_shapes)
    }

    fn lower_mod_to_sql(
        &self,
        plan: &ModPlan,
        param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        sql::lower_mod(plan, param_shapes)
    }
}

/// Introspects all user tables and views on an open SQLite connection into a `Catalog`.
pub(crate) fn introspect_connection(conn: &rusqlite::Connection) -> Result<Catalog, DialectError> {
    let mut catalog = Catalog::new();
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|e| DialectError(e.to_string()))?;
    let table_names: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| DialectError(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DialectError(e.to_string()))?;

    let mut without_rowid = BTreeSet::new();
    {
        let mut tl_stmt = conn
            .prepare("PRAGMA main.table_list")
            .map_err(|e| DialectError(e.to_string()))?;
        let tl_rows = tl_stmt
            .query_map([], |row| {
                let name: String = row.get(1)?;
                let wr: i64 = row.get(4)?;
                Ok((name, wr))
            })
            .map_err(|e| DialectError(e.to_string()))?;
        for row in tl_rows {
            let (name, wr) = row.map_err(|e| DialectError(e.to_string()))?;
            if wr != 0 {
                without_rowid.insert(name);
            }
        }
    }

    for table_name in table_names {
        let is_without_rowid = without_rowid.contains(&table_name);
        let pragma = format!("PRAGMA table_xinfo({})", sql::quote_ident(&table_name));
        let mut p_stmt = conn
            .prepare(&pragma)
            .map_err(|e| DialectError(e.to_string()))?;
        let mut columns = BTreeMap::new();
        let mut defaults = BTreeSet::new();
        let mut generated = BTreeSet::new();
        let rows = p_stmt
            .query_map([], |row| {
                let col_name: String = row.get(1)?;
                let col_type: String = row.get(2)?;
                let notnull: i64 = row.get(3)?;
                let dflt: Option<rusqlite::types::Value> = row.get(4)?;
                let pk: i64 = row.get(5)?;
                let hidden: i64 = row.get(6)?;
                Ok((col_name, col_type, notnull, dflt, pk, hidden))
            })
            .map_err(|e| DialectError(e.to_string()))?;
        let mut raw_cols = Vec::new();
        let mut pk_count = 0usize;
        for row in rows {
            let item = row.map_err(|e| DialectError(e.to_string()))?;
            if item.5 == 1 {
                // Skip SQLite internal hidden columns (e.g. virtual table hidden cols).
                continue;
            }
            if item.4 > 0 {
                pk_count += 1;
            }
            raw_cols.push(item);
        }
        for (col_name, col_type, notnull, dflt, pk, hidden) in raw_cols {
            let base_ty = map_sqlite_declared_type(&col_type);
            // SQLite reports `notnull = 0` on `INTEGER PRIMARY KEY` (rowid alias); treat PKs as non-null.
            let is_non_null = notnull != 0 || pk > 0;
            let ty = if is_non_null {
                base_ty
            } else {
                Type::maybe(base_ty)
            };
            let is_rowid_pk = !is_without_rowid
                && pk == 1
                && pk_count == 1
                && col_type.trim().eq_ignore_ascii_case("INTEGER");
            let has_default = is_rowid_pk
                || matches!(dflt, Some(v) if !matches!(v, rusqlite::types::Value::Null));
            if has_default || hidden == 2 || hidden == 3 {
                defaults.insert(col_name.clone());
            }
            if hidden == 2 || hidden == 3 {
                generated.insert(col_name.clone());
            }
            columns.insert(col_name, ty);
        }
        let mut schema = TableSchema::new(table_name, columns);
        schema.defaults = defaults;
        schema.generated = generated;
        catalog.add_table(schema);
    }
    Ok(catalog)
}

/// Maps a SQLite declared column type string (using SQLite affinity rules) to an rpcql scalar type.
fn map_sqlite_declared_type(decl: &str) -> Type {
    let upper = decl.trim().to_ascii_uppercase();
    if upper.contains("BOOL") {
        Type::bool()
    } else if upper.contains("INT") {
        Type::int()
    } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        Type::scalar("text")
    } else if upper.contains("BLOB") {
        Type::scalar("blob")
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        Type::scalar("real")
    } else if upper.is_empty() {
        Type::scalar("text")
    } else {
        // Fallback numeric affinity maps to `real`.
        Type::scalar("real")
    }
}

use rpcql_core::{Catalog, DialectError, TableSchema, Type};
use std::collections::{BTreeMap, HashSet};

/// Offline PostgreSQL DDL interpreter.
///
/// Parses DDL statements with `sqlparser`'s `PostgreSqlDialect` and replays
/// `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, and `CREATE TYPE ... AS ENUM`
/// into an in-memory `Catalog` without requiring a live PostgreSQL connection.
pub fn load_schema_ddl(ddl: &str) -> Result<Catalog, DialectError> {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    let statements = sqlparser::parser::Parser::parse_sql(&dialect, ddl)
        .map_err(|e| DialectError(format!("failed to parse PostgreSQL DDL: {e}")))?;

    let mut catalog = Catalog::new();
    let mut custom_enums: HashSet<String> = HashSet::new();

    for stmt in statements {
        match stmt {
            sqlparser::ast::Statement::CreateType {
                name,
                representation,
            } => {
                if matches!(
                    representation,
                    sqlparser::ast::UserDefinedTypeRepresentation::Enum { .. }
                ) {
                    custom_enums.insert(normalize_object_name(&name));
                }
            }
            sqlparser::ast::Statement::CreateTable(ct) => {
                let table_name = normalize_object_name(&ct.name);
                if catalog.get(&table_name).is_some() {
                    if ct.if_not_exists {
                        continue;
                    }
                    return Err(DialectError(format!(
                        "table `{table_name}` already exists"
                    )));
                }
                let mut columns: BTreeMap<String, Type> = BTreeMap::new();

                if let Some(like_name) = &ct.like {
                    let src_name = normalize_object_name(like_name);
                    if let Some(src) = catalog.get(&src_name) {
                        columns.extend(src.columns.clone());
                    }
                }

                for col in &ct.columns {
                    let (col_name, ty) = parse_column_def(col, &custom_enums)?;
                    columns.insert(col_name, ty);
                }

                // Apply table-level PRIMARY KEY constraints (marks member columns non-null).
                for constraint in &ct.constraints {
                    if let sqlparser::ast::TableConstraint::PrimaryKey {
                        columns: pk_cols, ..
                    } = constraint
                    {
                        for pk in pk_cols {
                            let cname = normalize_ident(pk);
                            if let Some(ty) = columns.get_mut(&cname) {
                                *ty = ty.unwrap_maybe().clone();
                            }
                        }
                    }
                }

                catalog.add_table(TableSchema::new(table_name, columns));
            }
            sqlparser::ast::Statement::AlterTable {
                name,
                if_exists,
                operations,
                ..
            } => {
                let mut table_name = normalize_object_name(&name);
                if catalog.get(&table_name).is_none() {
                    if if_exists {
                        continue;
                    }
                    return Err(DialectError(format!(
                        "ALTER TABLE references unknown table `{table_name}`"
                    )));
                }
                for op in operations {
                    match op {
                        sqlparser::ast::AlterTableOperation::AddColumn {
                            column_def,
                            if_not_exists,
                            ..
                        } => {
                            let (col_name, ty) = parse_column_def(&column_def, &custom_enums)?;
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if if_not_exists && tbl.columns.contains_key(&col_name) {
                                continue;
                            }
                            tbl.columns.insert(col_name, ty);
                        }
                        sqlparser::ast::AlterTableOperation::DropColumn {
                            column_name,
                            if_exists: col_if_exists,
                            ..
                        } => {
                            let cname = normalize_ident(&column_name);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if tbl.columns.remove(&cname).is_none() && !col_if_exists {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` DROP COLUMN: unknown column `{cname}`"
                                )));
                            }
                        }
                        sqlparser::ast::AlterTableOperation::RenameColumn {
                            old_column_name,
                            new_column_name,
                        } => {
                            let old_c = normalize_ident(&old_column_name);
                            let new_c = normalize_ident(&new_column_name);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            let ty = tbl.columns.remove(&old_c).ok_or_else(|| {
                                DialectError(format!(
                                    "ALTER TABLE `{table_name}` RENAME COLUMN: unknown column `{old_c}`"
                                ))
                            })?;
                            tbl.columns.insert(new_c, ty);
                        }
                        sqlparser::ast::AlterTableOperation::RenameTable {
                            table_name: new_name,
                        } => {
                            let new_t = normalize_object_name(&new_name);
                            if let Some(mut tbl) = catalog.tables.remove(&table_name) {
                                tbl.name = new_t.clone();
                                catalog.tables.insert(new_t.clone(), tbl);
                                table_name = new_t;
                            }
                        }
                        sqlparser::ast::AlterTableOperation::AlterColumn { column_name, op } => {
                            let cname = normalize_ident(&column_name);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            let Some(ty) = tbl.columns.get_mut(&cname) else {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` ALTER COLUMN: unknown column `{cname}`"
                                )));
                            };
                            match op {
                                sqlparser::ast::AlterColumnOperation::SetNotNull => {
                                    *ty = ty.unwrap_maybe().clone();
                                }
                                sqlparser::ast::AlterColumnOperation::DropNotNull => {
                                    *ty = Type::maybe(ty.clone());
                                }
                                sqlparser::ast::AlterColumnOperation::SetDataType {
                                    data_type,
                                    ..
                                } => {
                                    let was_maybe = ty.is_maybe();
                                    let (base, is_serial) =
                                        map_pg_data_type(&data_type, &custom_enums);
                                    *ty = if was_maybe && !is_serial {
                                        Type::maybe(base)
                                    } else {
                                        base
                                    };
                                }
                                // Ignore default / statistics / storage / comment changes.
                                _ => {}
                            }
                        }
                        sqlparser::ast::AlterTableOperation::AddConstraint(constraint) => {
                            if let sqlparser::ast::TableConstraint::PrimaryKey {
                                columns: pk_cols,
                                ..
                            } = constraint
                            {
                                let tbl = catalog.tables.get_mut(&table_name).unwrap();
                                for pk in pk_cols {
                                    let cname = normalize_ident(&pk);
                                    if let Some(ty) = tbl.columns.get_mut(&cname) {
                                        *ty = ty.unwrap_maybe().clone();
                                    }
                                }
                            }
                        }
                        // Ignore DROP CONSTRAINT, OWNER TO, RLS, REPLICA IDENTITY, etc.
                        _ => {}
                    }
                }
            }
            sqlparser::ast::Statement::Drop {
                object_type: sqlparser::ast::ObjectType::Table,
                if_exists,
                names,
                ..
            } => {
                for name in names {
                    let tname = normalize_object_name(&name);
                    if catalog.tables.remove(&tname).is_none() && !if_exists {
                        return Err(DialectError(format!(
                            "DROP TABLE references unknown table `{tname}`"
                        )));
                    }
                }
            }
            // Ignore non-schema-defining statements commonly found in migration scripts.
            sqlparser::ast::Statement::CreateIndex(_)
            | sqlparser::ast::Statement::Comment { .. }
            | sqlparser::ast::Statement::CreateExtension { .. }
            | sqlparser::ast::Statement::CreateSchema { .. }
            | sqlparser::ast::Statement::CreateSequence { .. }
            | sqlparser::ast::Statement::SetVariable { .. }
            | sqlparser::ast::Statement::StartTransaction { .. }
            | sqlparser::ast::Statement::Commit { .. }
            | sqlparser::ast::Statement::Drop { .. } => {}
            other => {
                return Err(DialectError(format!(
                    "unsupported statement in PostgreSQL DDL: {other}"
                )));
            }
        }
    }

    Ok(catalog)
}

fn parse_column_def(
    col: &sqlparser::ast::ColumnDef,
    custom_enums: &HashSet<String>,
) -> Result<(String, Type), DialectError> {
    let name = normalize_ident(&col.name);
    let (base, is_serial) = map_pg_data_type(&col.data_type, custom_enums);
    let mut non_null = is_serial;
    for opt in &col.options {
        match &opt.option {
            sqlparser::ast::ColumnOption::NotNull
            | sqlparser::ast::ColumnOption::Unique {
                is_primary: true, ..
            }
            | sqlparser::ast::ColumnOption::Generated {
                generated_as:
                    sqlparser::ast::GeneratedAs::Always | sqlparser::ast::GeneratedAs::ByDefault,
                ..
            } => {
                non_null = true;
            }
            sqlparser::ast::ColumnOption::Null => {
                non_null = false;
            }
            _ => {}
        }
    }
    let ty = if non_null { base } else { Type::maybe(base) };
    Ok((name, ty))
}

fn normalize_ident(ident: &sqlparser::ast::Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_ascii_lowercase()
    }
}

fn normalize_object_name(name: &sqlparser::ast::ObjectName) -> String {
    name.0
        .last()
        .map(normalize_ident)
        .unwrap_or_default()
}

/// Maps a `sqlparser` PostgreSQL `DataType` to `(rpcql Type, is_implicitly_not_null)`.
fn map_pg_data_type(dt: &sqlparser::ast::DataType, custom_enums: &HashSet<String>) -> (Type, bool) {
    match dt {
        sqlparser::ast::DataType::Boolean | sqlparser::ast::DataType::Bool => (Type::bool(), false),
        sqlparser::ast::DataType::SmallInt(_)
        | sqlparser::ast::DataType::Int(_)
        | sqlparser::ast::DataType::Integer(_)
        | sqlparser::ast::DataType::BigInt(_)
        | sqlparser::ast::DataType::Int2(_)
        | sqlparser::ast::DataType::Int4(_)
        | sqlparser::ast::DataType::Int8(_)
        | sqlparser::ast::DataType::TinyInt(_)
        | sqlparser::ast::DataType::MediumInt(_) => (Type::int(), false),
        sqlparser::ast::DataType::Real
        | sqlparser::ast::DataType::Float(_)
        | sqlparser::ast::DataType::Float4
        | sqlparser::ast::DataType::Float8
        | sqlparser::ast::DataType::Double
        | sqlparser::ast::DataType::DoublePrecision => (Type::scalar("float8"), false),
        sqlparser::ast::DataType::Numeric(_) | sqlparser::ast::DataType::Decimal(_) => {
            (Type::scalar("numeric"), false)
        }
        sqlparser::ast::DataType::Text
        | sqlparser::ast::DataType::String(_)
        | sqlparser::ast::DataType::Varchar(_)
        | sqlparser::ast::DataType::CharVarying(_)
        | sqlparser::ast::DataType::CharacterVarying(_)
        | sqlparser::ast::DataType::Char(_)
        | sqlparser::ast::DataType::Character(_)
        | sqlparser::ast::DataType::Clob(_) => (Type::scalar("text"), false),
        sqlparser::ast::DataType::Bytea
        | sqlparser::ast::DataType::Binary(_)
        | sqlparser::ast::DataType::Varbinary(_)
        | sqlparser::ast::DataType::Blob(_) => (Type::scalar("bytea"), false),
        sqlparser::ast::DataType::Uuid => (Type::scalar("uuid"), false),
        sqlparser::ast::DataType::Date => (Type::scalar("date"), false),
        sqlparser::ast::DataType::Time(_, _) => (Type::scalar("time"), false),
        sqlparser::ast::DataType::Timestamp(_, tz) => match tz {
            sqlparser::ast::TimezoneInfo::WithTimeZone | sqlparser::ast::TimezoneInfo::Tz => {
                (Type::scalar("timestamptz"), false)
            }
            _ => (Type::scalar("timestamp"), false),
        },
        sqlparser::ast::DataType::Interval => (Type::scalar("interval"), false),
        sqlparser::ast::DataType::JSON => (Type::scalar("json"), false),
        sqlparser::ast::DataType::JSONB => (Type::scalar("jsonb"), false),
        sqlparser::ast::DataType::Custom(name, _) => {
            let n = normalize_object_name(name);
            match n.as_str() {
                "serial" | "serial4" | "bigserial" | "serial8" | "smallserial" | "serial2" => {
                    (Type::int(), true)
                }
                other => (
                    crate::schema::map_pg_type_name(other, custom_enums.contains(other)),
                    false,
                ),
            }
        }
        other => (Type::scalar(other.to_string().to_ascii_lowercase()), false),
    }
}

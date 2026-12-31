use rpcql_core::{Catalog, DialectError, TableSchema, Type};
use std::collections::BTreeMap;

/// Offline MySQL / MariaDB DDL interpreter.
///
/// Parses DDL statements with `sqlparser`'s `MySqlDialect` and replays
/// `CREATE TABLE`, `ALTER TABLE`, and `DROP TABLE` into an in-memory `Catalog`
/// without requiring a live database connection.
pub fn load_schema_ddl(ddl: &str) -> Result<Catalog, DialectError> {
    let dialect = sqlparser::dialect::MySqlDialect {};
    let statements = sqlparser::parser::Parser::parse_sql(&dialect, ddl)
        .map_err(|e| DialectError(format!("failed to parse MySQL DDL: {e}")))?;

    let mut catalog = Catalog::new();

    for stmt in statements {
        match stmt {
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
                let mut tbl_schema = TableSchema::new(table_name.clone(), BTreeMap::new());

                if let Some(like_name) = &ct.like {
                    let src_name = normalize_object_name(like_name);
                    let Some(src) = catalog.get(&src_name) else {
                        return Err(DialectError(format!(
                            "CREATE TABLE `{table_name}` LIKE references unknown table `{src_name}`"
                        )));
                    };
                    tbl_schema.columns.extend(src.columns.clone());
                    tbl_schema.defaults.extend(src.defaults.clone());
                    tbl_schema.generated.extend(src.generated.clone());
                }

                for col in &ct.columns {
                    let parsed = parse_column_def(col);
                    tbl_schema.columns.insert(parsed.name.clone(), parsed.ty);
                    if parsed.has_default {
                        tbl_schema.defaults.insert(parsed.name.clone());
                    }
                    if parsed.is_generated {
                        tbl_schema.generated.insert(parsed.name);
                    }
                }

                for constraint in &ct.constraints {
                    if let sqlparser::ast::TableConstraint::PrimaryKey {
                        columns: pk_cols, ..
                    } = constraint
                    {
                        for pk in pk_cols {
                            let cname = normalize_ident(pk);
                            if let Some(ty) = tbl_schema.columns.get_mut(&cname) {
                                *ty = ty.unwrap_maybe().clone();
                            }
                        }
                    }
                }

                catalog.add_table(tbl_schema);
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
                            let parsed = parse_column_def(&column_def);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if if_not_exists && tbl.columns.contains_key(&parsed.name) {
                                continue;
                            }
                            tbl.columns.insert(parsed.name.clone(), parsed.ty);
                            if parsed.has_default {
                                tbl.defaults.insert(parsed.name.clone());
                            }
                            if parsed.is_generated {
                                tbl.generated.insert(parsed.name);
                            }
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
                            tbl.defaults.remove(&cname);
                            tbl.generated.remove(&cname);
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
                            tbl.columns.insert(new_c.clone(), ty);
                            if tbl.defaults.remove(&old_c) {
                                tbl.defaults.insert(new_c.clone());
                            }
                            if tbl.generated.remove(&old_c) {
                                tbl.generated.insert(new_c);
                            }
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
                        sqlparser::ast::AlterTableOperation::ChangeColumn {
                            old_name,
                            new_name,
                            data_type,
                            options,
                            ..
                        } => {
                            let old_c = normalize_ident(&old_name);
                            let new_c = normalize_ident(&new_name);
                            let col_def = sqlparser::ast::ColumnDef {
                                name: new_name,
                                data_type,
                                collation: None,
                                options: options
                                    .into_iter()
                                    .map(|option| sqlparser::ast::ColumnOptionDef {
                                        name: None,
                                        option,
                                    })
                                    .collect(),
                            };
                            let parsed = parse_column_def(&col_def);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if tbl.columns.remove(&old_c).is_none() {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` CHANGE COLUMN: unknown column `{old_c}`"
                                )));
                            }
                            tbl.defaults.remove(&old_c);
                            tbl.generated.remove(&old_c);
                            tbl.columns.insert(new_c.clone(), parsed.ty);
                            if parsed.has_default {
                                tbl.defaults.insert(new_c.clone());
                            }
                            if parsed.is_generated {
                                tbl.generated.insert(new_c);
                            }
                        }
                        sqlparser::ast::AlterTableOperation::ModifyColumn {
                            col_name,
                            data_type,
                            options,
                            ..
                        } => {
                            let cname = normalize_ident(&col_name);
                            let col_def = sqlparser::ast::ColumnDef {
                                name: col_name,
                                data_type,
                                collation: None,
                                options: options
                                    .into_iter()
                                    .map(|option| sqlparser::ast::ColumnOptionDef {
                                        name: None,
                                        option,
                                    })
                                    .collect(),
                            };
                            let parsed = parse_column_def(&col_def);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if !tbl.columns.contains_key(&cname) {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` MODIFY COLUMN: unknown column `{cname}`"
                                )));
                            }
                            tbl.defaults.remove(&cname);
                            tbl.generated.remove(&cname);
                            tbl.columns.insert(cname.clone(), parsed.ty);
                            if parsed.has_default {
                                tbl.defaults.insert(cname.clone());
                            }
                            if parsed.is_generated {
                                tbl.generated.insert(cname);
                            }
                        }
                        sqlparser::ast::AlterTableOperation::AlterColumn { column_name, op } => {
                            let cname = normalize_ident(&column_name);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if !tbl.columns.contains_key(&cname) {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` ALTER COLUMN: unknown column `{cname}`"
                                )));
                            }
                            match op {
                                sqlparser::ast::AlterColumnOperation::SetDefault { .. } => {
                                    tbl.defaults.insert(cname);
                                }
                                sqlparser::ast::AlterColumnOperation::DropDefault => {
                                    tbl.defaults.remove(&cname);
                                }
                                sqlparser::ast::AlterColumnOperation::SetNotNull => {
                                    if let Some(ty) = tbl.columns.get_mut(&cname) {
                                        *ty = ty.unwrap_maybe().clone();
                                    }
                                }
                                sqlparser::ast::AlterColumnOperation::DropNotNull => {
                                    if let Some(ty) = tbl.columns.get_mut(&cname) {
                                        *ty = Type::maybe(ty.clone());
                                    }
                                }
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
            sqlparser::ast::Statement::CreateIndex(_)
            | sqlparser::ast::Statement::Comment { .. }
            | sqlparser::ast::Statement::CreateDatabase { .. }
            | sqlparser::ast::Statement::CreateSchema { .. }
            | sqlparser::ast::Statement::SetVariable { .. }
            | sqlparser::ast::Statement::SetNames { .. }
            | sqlparser::ast::Statement::SetNamesDefault {}
            | sqlparser::ast::Statement::StartTransaction { .. }
            | sqlparser::ast::Statement::Commit { .. }
            | sqlparser::ast::Statement::Use(_)
            | sqlparser::ast::Statement::Drop { .. } => {}
            other => {
                return Err(DialectError(format!(
                    "unsupported statement in MySQL DDL: {other}"
                )));
            }
        }
    }

    Ok(catalog)
}

struct ParsedColumn {
    name: String,
    ty: Type,
    has_default: bool,
    is_generated: bool,
}

fn parse_column_def(col: &sqlparser::ast::ColumnDef) -> ParsedColumn {
    let name = normalize_ident(&col.name);
    let base = map_mysql_data_type(&col.data_type);
    let mut non_null = false;
    let mut has_default = false;
    let mut is_generated = false;

    for opt in &col.options {
        match &opt.option {
            sqlparser::ast::ColumnOption::NotNull
            | sqlparser::ast::ColumnOption::Unique {
                is_primary: true, ..
            } => {
                non_null = true;
            }
            sqlparser::ast::ColumnOption::Generated { .. } => {
                has_default = true;
                is_generated = true;
            }
            sqlparser::ast::ColumnOption::Default(_) => {
                has_default = true;
            }
            sqlparser::ast::ColumnOption::Null => {
                non_null = false;
            }
            sqlparser::ast::ColumnOption::DialectSpecific(tokens) => {
                let is_auto_inc = tokens.iter().any(|tok| {
                    tok.to_string().eq_ignore_ascii_case("AUTO_INCREMENT")
                });
                if is_auto_inc {
                    has_default = true;
                    non_null = true;
                }
            }
            _ => {}
        }
    }

    let ty = if non_null { base } else { Type::maybe(base) };
    ParsedColumn {
        name,
        ty,
        has_default,
        is_generated,
    }
}

fn normalize_ident(ident: &sqlparser::ast::Ident) -> String {
    ident.value.to_ascii_lowercase()
}

fn normalize_object_name(name: &sqlparser::ast::ObjectName) -> String {
    name.0.last().map(normalize_ident).unwrap_or_default()
}

fn map_mysql_data_type(dt: &sqlparser::ast::DataType) -> Type {
    match dt {
        sqlparser::ast::DataType::Boolean | sqlparser::ast::DataType::Bool => Type::bool(),
        sqlparser::ast::DataType::TinyInt(Some(1))
        | sqlparser::ast::DataType::UnsignedTinyInt(Some(1)) => Type::bool(),
        sqlparser::ast::DataType::TinyInt(_)
        | sqlparser::ast::DataType::SmallInt(_)
        | sqlparser::ast::DataType::MediumInt(_)
        | sqlparser::ast::DataType::Int(_)
        | sqlparser::ast::DataType::Integer(_)
        | sqlparser::ast::DataType::BigInt(_)
        | sqlparser::ast::DataType::Int2(_)
        | sqlparser::ast::DataType::Int4(_)
        | sqlparser::ast::DataType::Int8(_)
        | sqlparser::ast::DataType::UnsignedInt(_)
        | sqlparser::ast::DataType::UnsignedInteger(_)
        | sqlparser::ast::DataType::UnsignedInt2(_)
        | sqlparser::ast::DataType::UnsignedInt4(_)
        | sqlparser::ast::DataType::UnsignedInt8(_)
        | sqlparser::ast::DataType::UnsignedBigInt(_)
        | sqlparser::ast::DataType::UnsignedSmallInt(_)
        | sqlparser::ast::DataType::UnsignedTinyInt(_)
        | sqlparser::ast::DataType::UnsignedMediumInt(_)
        | sqlparser::ast::DataType::Bit(_) => Type::int(),
        sqlparser::ast::DataType::Real
        | sqlparser::ast::DataType::Float(_)
        | sqlparser::ast::DataType::Float4
        | sqlparser::ast::DataType::Float8
        | sqlparser::ast::DataType::Double
        | sqlparser::ast::DataType::DoublePrecision => Type::scalar("float8"),
        sqlparser::ast::DataType::Numeric(_)
        | sqlparser::ast::DataType::Decimal(_)
        | sqlparser::ast::DataType::Dec(_)
        | sqlparser::ast::DataType::BigDecimal(_) => Type::scalar("numeric"),
        sqlparser::ast::DataType::Text
        | sqlparser::ast::DataType::TinyText
        | sqlparser::ast::DataType::MediumText
        | sqlparser::ast::DataType::LongText
        | sqlparser::ast::DataType::String(_)
        | sqlparser::ast::DataType::Varchar(_)
        | sqlparser::ast::DataType::Nvarchar(_)
        | sqlparser::ast::DataType::CharVarying(_)
        | sqlparser::ast::DataType::CharacterVarying(_)
        | sqlparser::ast::DataType::Char(_)
        | sqlparser::ast::DataType::Character(_)
        | sqlparser::ast::DataType::Clob(_)
        | sqlparser::ast::DataType::Enum(..)
        | sqlparser::ast::DataType::Set(_) => Type::scalar("text"),
        sqlparser::ast::DataType::Bytea
        | sqlparser::ast::DataType::Binary(_)
        | sqlparser::ast::DataType::Varbinary(_)
        | sqlparser::ast::DataType::Blob(_)
        | sqlparser::ast::DataType::TinyBlob
        | sqlparser::ast::DataType::MediumBlob
        | sqlparser::ast::DataType::LongBlob => Type::scalar("blob"),
        sqlparser::ast::DataType::Datetime(_) => Type::scalar("datetime"),
        sqlparser::ast::DataType::Timestamp(_, _) => Type::scalar("timestamp"),
        sqlparser::ast::DataType::Date => Type::scalar("date"),
        sqlparser::ast::DataType::Time(_, _) => Type::scalar("time"),
        sqlparser::ast::DataType::JSON | sqlparser::ast::DataType::JSONB => Type::scalar("json"),
        other => {
            let raw = other.to_string();
            let base = raw.split('(').next().unwrap_or(&raw);
            crate::schema::map_mysql_type_name(base, &raw)
        }
    }
}

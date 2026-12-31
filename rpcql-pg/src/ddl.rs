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
                let mut tbl_schema = TableSchema::new(table_name.clone(), BTreeMap::new());

                if let Some(like_name) = &ct.like {
                    copy_like_table(&mut tbl_schema, like_name, &catalog)?;
                }

                for col in &ct.columns {
                    // sqlparser 0.53 parses PG `CREATE TABLE copy (LIKE base)` as a column
                    // named unquoted `LIKE` whose data type is the custom source table name.
                    if col.name.quote_style.is_none()
                        && col.name.value.eq_ignore_ascii_case("like")
                        && col.collation.is_none()
                        && col.options.is_empty()
                    {
                        if let sqlparser::ast::DataType::Custom(src_obj, mods) = &col.data_type {
                            if mods.is_empty() {
                                copy_like_table(&mut tbl_schema, src_obj, &catalog)?;
                                continue;
                            }
                        }
                    }
                    let parsed = parse_column_def(col, &custom_enums)?;
                    if tbl_schema.columns.contains_key(&parsed.name) {
                        return Err(DialectError(format!(
                            "CREATE TABLE `{table_name}`: duplicate column `{}`",
                            parsed.name
                        )));
                    }
                    tbl_schema.columns.insert(parsed.name.clone(), parsed.ty);
                    if parsed.has_default {
                        tbl_schema.defaults.insert(parsed.name.clone());
                    }
                    if parsed.is_generated {
                        tbl_schema.generated.insert(parsed.name.clone());
                    }
                    if let Some(ct_name) = parsed.custom_type {
                        tbl_schema.custom_types.insert(parsed.name, ct_name);
                    }
                }

                // Apply table-level PRIMARY KEY constraints (marks member columns non-null).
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
                            let parsed = parse_column_def(&column_def, &custom_enums)?;
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if tbl.columns.contains_key(&parsed.name) {
                                if if_not_exists {
                                    continue;
                                }
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` ADD COLUMN: column `{}` already exists",
                                    parsed.name
                                )));
                            }
                            tbl.columns.insert(parsed.name.clone(), parsed.ty);
                            if parsed.has_default {
                                tbl.defaults.insert(parsed.name.clone());
                            }
                            if parsed.is_generated {
                                tbl.generated.insert(parsed.name.clone());
                            }
                            if let Some(ct_name) = parsed.custom_type {
                                tbl.custom_types.insert(parsed.name, ct_name);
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
                            tbl.custom_types.remove(&cname);
                        }
                        sqlparser::ast::AlterTableOperation::RenameColumn {
                            old_column_name,
                            new_column_name,
                        } => {
                            let old_c = normalize_ident(&old_column_name);
                            let new_c = normalize_ident(&new_column_name);
                            let tbl = catalog.tables.get_mut(&table_name).unwrap();
                            if !tbl.columns.contains_key(&old_c) {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` RENAME COLUMN: unknown column `{old_c}`"
                                )));
                            }
                            if old_c == new_c {
                                continue;
                            }
                            if tbl.columns.contains_key(&new_c) {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` RENAME COLUMN: column `{new_c}` already exists"
                                )));
                            }
                            let ty = tbl.columns.remove(&old_c).unwrap();
                            tbl.columns.insert(new_c.clone(), ty);
                            if tbl.defaults.remove(&old_c) {
                                tbl.defaults.insert(new_c.clone());
                            }
                            if tbl.generated.remove(&old_c) {
                                tbl.generated.insert(new_c.clone());
                            }
                            if let Some(ct_name) = tbl.custom_types.remove(&old_c) {
                                tbl.custom_types.insert(new_c, ct_name);
                            }
                        }
                        sqlparser::ast::AlterTableOperation::RenameTable {
                            table_name: new_name,
                        } => {
                            let new_t = normalize_object_name(&new_name);
                            if new_t == table_name {
                                continue;
                            }
                            if catalog.tables.contains_key(&new_t) {
                                return Err(DialectError(format!(
                                    "ALTER TABLE `{table_name}` RENAME TO: table `{new_t}` already exists"
                                )));
                            }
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
                                    if let Some(ct_name) =
                                        custom_enum_name(&data_type, &custom_enums)
                                    {
                                        tbl.custom_types.insert(cname, ct_name);
                                    } else {
                                        tbl.custom_types.remove(&cname);
                                    }
                                }
                                sqlparser::ast::AlterColumnOperation::SetDefault { .. } => {
                                    tbl.defaults.insert(cname);
                                }
                                sqlparser::ast::AlterColumnOperation::DropDefault => {
                                    tbl.defaults.remove(&cname);
                                }
                                // Ignore statistics / storage / comment changes.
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
            sqlparser::ast::Statement::Drop {
                object_type: sqlparser::ast::ObjectType::Type,
                names,
                ..
            } => {
                for name in names {
                    custom_enums.remove(&normalize_object_name(&name));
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

struct ParsedColumn {
    name: String,
    ty: Type,
    has_default: bool,
    is_generated: bool,
    custom_type: Option<String>,
}

fn copy_like_table(
    target: &mut TableSchema,
    like_name: &sqlparser::ast::ObjectName,
    catalog: &Catalog,
) -> Result<(), DialectError> {
    let src_name = normalize_object_name(like_name);
    let src = catalog.get(&src_name).ok_or_else(|| {
        DialectError(format!(
            "CREATE TABLE `{}` LIKE references unknown table `{src_name}`",
            target.name
        ))
    })?;
    for (col, ty) in &src.columns {
        if target.columns.contains_key(col) {
            return Err(DialectError(format!(
                "CREATE TABLE `{}`: duplicate column `{col}`",
                target.name
            )));
        }
        target.columns.insert(col.clone(), ty.clone());
    }
    target.defaults.extend(src.defaults.clone());
    target.generated.extend(src.generated.clone());
    target.custom_types.extend(src.custom_types.clone());
    Ok(())
}

fn custom_enum_name(
    dt: &sqlparser::ast::DataType,
    custom_enums: &HashSet<String>,
) -> Option<String> {
    match dt {
        sqlparser::ast::DataType::Custom(obj_name, _) => {
            let n = normalize_object_name(obj_name);
            custom_enums.contains(&n).then_some(n)
        }
        _ => None,
    }
}

fn parse_column_def(
    col: &sqlparser::ast::ColumnDef,
    custom_enums: &HashSet<String>,
) -> Result<ParsedColumn, DialectError> {
    let name = normalize_ident(&col.name);
    let (base, is_serial) = map_pg_data_type(&col.data_type, custom_enums);
    let custom_type = custom_enum_name(&col.data_type, custom_enums);
    let mut non_null = is_serial;
    let mut has_default = is_serial;
    let mut is_generated = false;
    for opt in &col.options {
        match &opt.option {
            sqlparser::ast::ColumnOption::NotNull
            | sqlparser::ast::ColumnOption::Unique {
                is_primary: true, ..
            } => {
                non_null = true;
            }
            sqlparser::ast::ColumnOption::Generated {
                generated_as,
                generation_expr,
                ..
            } => {
                has_default = true;
                match generated_as {
                    sqlparser::ast::GeneratedAs::Always => {
                        is_generated = true;
                        if generation_expr.is_none() {
                            non_null = true;
                        }
                    }
                    sqlparser::ast::GeneratedAs::ByDefault => {
                        non_null = true;
                    }
                    sqlparser::ast::GeneratedAs::ExpStored => {
                        is_generated = true;
                    }
                }
            }
            sqlparser::ast::ColumnOption::Default(_) => {
                has_default = true;
            }
            sqlparser::ast::ColumnOption::Null => {
                non_null = false;
            }
            _ => {}
        }
    }
    let ty = if non_null { base } else { Type::maybe(base) };
    Ok(ParsedColumn {
        name,
        ty,
        has_default,
        is_generated,
        custom_type,
    })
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
        sqlparser::ast::DataType::Array(elem_def) => {
            let inner = match elem_def {
                sqlparser::ast::ArrayElemTypeDef::SquareBracket(t, _)
                | sqlparser::ast::ArrayElemTypeDef::AngleBracket(t)
                | sqlparser::ast::ArrayElemTypeDef::Parenthesis(t) => Some(t.as_ref()),
                sqlparser::ast::ArrayElemTypeDef::None => None,
            };
            if let Some(mut inner_dt) = inner {
                while let sqlparser::ast::DataType::Array(
                    sqlparser::ast::ArrayElemTypeDef::SquareBracket(next, _),
                ) = inner_dt
                {
                    inner_dt = next.as_ref();
                }
                let (base, _) = map_pg_data_type(inner_dt, custom_enums);
                match base {
                    Type::Scalar(s) => (Type::scalar(format!("{}[]", s.as_str())), false),
                    other => (other, false),
                }
            } else {
                (Type::scalar("array"), false)
            }
        }
        sqlparser::ast::DataType::Custom(name, _) => {
            let n = normalize_object_name(name);
            if custom_enums.contains(&n) {
                return (Type::scalar("text"), false);
            }
            match n.as_str() {
                "serial" | "serial4" | "bigserial" | "serial8" | "smallserial" | "serial2" => {
                    (Type::int(), true)
                }
                other => (crate::schema::map_pg_type_name(other, false), false),
            }
        }
        other => (Type::scalar(other.to_string().to_ascii_lowercase()), false),
    }
}

use crate::types::{RecordType, Type};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Current serialization format version for all rpcql artifacts.
/// Version 0 is pre-release and may break without backwards compatibility.
pub const FORMAT_VERSION: u32 = 0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: BTreeMap<String, Type>,
    /// Column names with a database-side `DEFAULT` (or `SERIAL` / `IDENTITY`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub defaults: BTreeSet<String>,
    /// Column names declared `GENERATED ALWAYS` (read-only; cannot be assigned in `insert`/`update`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub generated: BTreeSet<String>,
    /// Optional dialect-specific SQL type names for columns mapped to opaque/text scalars
    /// (e.g. PostgreSQL `ENUM` type names needed when casting values in `INSERT`/`UPDATE`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_types: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl TableSchema {
    pub fn new(name: impl Into<String>, columns: BTreeMap<String, Type>) -> Self {
        Self {
            name: name.into(),
            columns,
            defaults: BTreeSet::new(),
            generated: BTreeSet::new(),
            custom_types: BTreeMap::new(),
            doc: None,
        }
    }

    pub fn has_default(&self, col: &str) -> bool {
        self.defaults.contains(col)
    }

    pub fn is_generated(&self, col: &str) -> bool {
        self.generated.contains(col)
    }

    /// True when `col` must be supplied in `insert` (non-nullable, no default, and not generated).
    pub fn is_required_on_insert(&self, col: &str) -> bool {
        let Some(ty) = self.columns.get(col) else {
            return false;
        };
        !ty.is_maybe() && !self.has_default(col) && !self.is_generated(col)
    }

    pub fn record_type(&self) -> RecordType {
        RecordType::new(self.columns.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub format_version: u32,
    pub tables: BTreeMap<String, TableSchema>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Catalog {
    pub fn new() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            tables: BTreeMap::new(),
        }
    }

    pub fn add_table(&mut self, table: TableSchema) {
        self.tables.insert(table.name.clone(), table);
    }

    pub fn get(&self, name: &str) -> Option<&TableSchema> {
        self.tables.get(name)
    }

    /// Checks that every table and column declared in `self` is compatibly satisfied by `actual`.
    /// Tables present only in `actual` and extra columns on existing tables are ignored, and
    /// narrowing `Maybe<T>` to `T` (e.g. `ALTER COLUMN ... SET NOT NULL`) is allowed.
    /// Missing tables/columns, incompatible base types, and widening `T` to `Maybe<T>` are
    /// reported as mismatches.
    pub fn diff(&self, actual: &Catalog) -> Vec<SchemaMismatch> {
        let mut mismatches = Vec::new();
        for (table_name, expected_table) in &self.tables {
            let Some(actual_table) = actual.tables.get(table_name) else {
                mismatches.push(SchemaMismatch::MissingTable {
                    table: table_name.clone(),
                });
                continue;
            };
            for (col_name, expected_ty) in &expected_table.columns {
                match actual_table.columns.get(col_name) {
                    None => mismatches.push(SchemaMismatch::MissingColumn {
                        table: table_name.clone(),
                        column: col_name.clone(),
                        expected: expected_ty.clone(),
                    }),
                    Some(actual_ty) if !is_type_compatible(expected_ty, actual_ty) => {
                        mismatches.push(SchemaMismatch::ColumnTypeMismatch {
                            table: table_name.clone(),
                            column: col_name.clone(),
                            expected: expected_ty.clone(),
                            actual: actual_ty.clone(),
                        });
                    }
                    Some(_) => {}
                }
            }
        }
        mismatches
    }

    /// Verifies that `actual` is compatibly satisfied by `self`, returning all mismatches on failure.
    pub fn verify_against(&self, actual: &Catalog) -> Result<(), SchemaMismatchError> {
        let mismatches = self.diff(actual);
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(SchemaMismatchError {
                mismatches,
                note: None,
            })
        }
    }
}

fn is_type_compatible(expected: &Type, actual: &Type) -> bool {
    expected == actual
        || matches!(expected, Type::Maybe(inner) if inner.as_ref() == actual)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaMismatch {
    MissingTable {
        table: String,
    },
    MissingColumn {
        table: String,
        column: String,
        expected: Type,
    },
    ColumnTypeMismatch {
        table: String,
        column: String,
        expected: Type,
        actual: Type,
    },
}

impl fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTable { table } => write!(f, "missing table `{table}`"),
            Self::MissingColumn {
                table,
                column,
                expected,
            } => write!(f, "missing column `{table}.{column}` (expected `{expected}`)"),
            Self::ColumnTypeMismatch {
                table,
                column,
                expected,
                actual,
            } => write!(
                f,
                "column `{table}.{column}` type mismatch: compiled as `{expected}`, database has `{actual}`"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMismatchError {
    pub mismatches: Vec<SchemaMismatch>,
    pub note: Option<String>,
}

impl fmt::Display for SchemaMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "database schema does not match compiled module ({} mismatch{}):",
            self.mismatches.len(),
            if self.mismatches.len() == 1 { "" } else { "es" }
        )?;
        for m in &self.mismatches {
            write!(f, "\n  - {m}")?;
        }
        if let Some(note) = &self.note {
            write!(f, "\n  note: {note}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SchemaMismatchError {}

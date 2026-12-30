use crate::types::{RecordType, Type};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Current serialization format version for all rpcql artifacts.
/// Version 0 is pre-release and may break without backwards compatibility.
pub const FORMAT_VERSION: u32 = 0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: BTreeMap<String, Type>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl TableSchema {
    pub fn new(name: impl Into<String>, columns: BTreeMap<String, Type>) -> Self {
        Self {
            name: name.into(),
            columns,
            doc: None,
        }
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

    /// Compares every table declared in `self` (the compile-time schema) against `actual`
    /// (the live database schema). Tables present only in `actual` are ignored so unrelated
    /// database or extension tables do not trigger false mismatches; extra columns on a
    /// checked table are reported.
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
                    Some(actual_ty) if actual_ty != expected_ty => {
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
            for (col_name, actual_ty) in &actual_table.columns {
                if !expected_table.columns.contains_key(col_name) {
                    mismatches.push(SchemaMismatch::ExtraColumn {
                        table: table_name.clone(),
                        column: col_name.clone(),
                        actual: actual_ty.clone(),
                    });
                }
            }
        }
        mismatches
    }

    /// Verifies that every table in `self` matches `actual`, returning all mismatches on failure.
    pub fn verify_against(&self, actual: &Catalog) -> Result<(), SchemaMismatchError> {
        let mismatches = self.diff(actual);
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(SchemaMismatchError { mismatches })
        }
    }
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
    ExtraColumn {
        table: String,
        column: String,
        actual: Type,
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
            Self::ExtraColumn {
                table,
                column,
                actual,
            } => write!(f, "unexpected column `{table}.{column}` of type `{actual}`"),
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
        Ok(())
    }
}

impl std::error::Error for SchemaMismatchError {}

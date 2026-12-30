use crate::types::{RecordType, Type};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
}

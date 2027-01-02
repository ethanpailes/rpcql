use crate::types::RowCardinality;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Resolved public RPC interface emitted by `rpcqlc` for downstream code generators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceSchema {
    pub format_version: u32,
    pub dialect: String,
    pub content_hash: String,
    pub structs: Vec<InterfaceStruct>,
    pub enums: Vec<InterfaceEnum>,
    pub queries: Vec<InterfaceQuery>,
    #[serde(default)]
    pub modifications: Vec<InterfaceMod>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceStruct {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub fields: Vec<InterfaceField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceEnum {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub variants: Vec<InterfaceVariant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceVariantKind {
    Unit,
    Tuple { fields: Vec<InterfaceType> },
    Struct { fields: Vec<InterfaceField> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceVariant {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(flatten)]
    pub kind: InterfaceVariantKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: InterfaceType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceQuery {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceRecordType,
    /// Full materialized RPC return type for non-`rel` or single-row queries (e.g. `First<R>`,
    /// `One<R>`, structs, enums, tuples, scalars, `Maybe`, `List`). Omitted (`None`) for plain
    /// `rel R` queries, which use `returns` directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<InterfaceType>,
}

impl InterfaceQuery {
    /// Returns the qualified runtime key used inside `CompiledModule` (`module::name` or `name`).
    pub fn runtime_name(&self) -> String {
        qualify_name(&self.module, &self.name, "::")
    }

    /// Returns the PostgreSQL wrapper function identifier (`module__name` or `name`).
    pub fn pg_fn_name(&self) -> String {
        qualify_name(&self.module, &self.name, "__")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceMod {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceModReturn,
}

impl InterfaceMod {
    /// Returns the qualified runtime key used inside `CompiledModule` (`module::name` or `name`).
    pub fn runtime_name(&self) -> String {
        qualify_name(&self.module, &self.name, "::")
    }

    /// Returns the PostgreSQL wrapper function identifier (`module__name` or `name`).
    pub fn pg_fn_name(&self) -> String {
        qualify_name(&self.module, &self.name, "__")
    }
}

pub fn qualify_name(module: &[String], name: &str, sep: &str) -> String {
    if module.is_empty() {
        name.to_string()
    } else {
        format!("{}{sep}{name}", module.join(sep))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceModReturn {
    Count,
    Rows {
        fields: BTreeMap<String, InterfaceType>,
        #[serde(default, skip_serializing_if = "RowCardinality::is_many")]
        cardinality: RowCardinality,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceRecordType {
    pub fields: BTreeMap<String, InterfaceType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceType {
    Scalar {
        name: String,
    },
    Maybe {
        inner: Box<InterfaceType>,
    },
    List {
        inner: Box<InterfaceType>,
    },
    Unit,
    Tuple {
        items: Vec<InterfaceType>,
    },
    Struct {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        module: Vec<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<InterfaceType>,
    },
    Enum {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        module: Vec<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<InterfaceType>,
    },
    TypeParam {
        name: String,
    },
    /// Anonymous record type (used inside composite query return types).
    Record {
        fields: BTreeMap<String, InterfaceType>,
    },
    /// Staged relation / single-row query embedded in a query return type or struct/enum field.
    Rel {
        row: BTreeMap<String, InterfaceType>,
        #[serde(default, skip_serializing_if = "RowCardinality::is_many")]
        cardinality: RowCardinality,
    },
}

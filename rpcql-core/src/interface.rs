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
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub fields: Vec<InterfaceField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceEnum {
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
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceRecordType,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceMod {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceModReturn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceModReturn {
    Count,
    Rows {
        fields: BTreeMap<String, InterfaceType>,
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
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<InterfaceType>,
    },
    Enum {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<InterfaceType>,
    },
    TypeParam {
        name: String,
    },
}

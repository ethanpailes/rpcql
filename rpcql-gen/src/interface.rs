use serde::Deserialize;
use std::collections::BTreeMap;

pub const EXPECTED_FORMAT_VERSION: u32 = 0;

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceSchema {
    pub format_version: u32,
    pub dialect: String,
    pub content_hash: String,
    #[serde(default)]
    pub structs: Vec<InterfaceStruct>,
    #[serde(default)]
    pub enums: Vec<InterfaceEnum>,
    #[serde(default)]
    pub queries: Vec<InterfaceQuery>,
    #[serde(default)]
    pub modifications: Vec<InterfaceMod>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceStruct {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub fields: Vec<InterfaceField>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceEnum {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub variants: Vec<InterfaceVariant>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceVariantKind {
    Unit,
    Tuple { fields: Vec<InterfaceType> },
    Struct { fields: Vec<InterfaceField> },
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceVariant {
    pub name: String,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(flatten)]
    pub kind: InterfaceVariantKind,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: InterfaceType,
    #[serde(default)]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceQuery {
    pub name: String,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceRecordType,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceMod {
    pub name: String,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub params: Vec<InterfaceField>,
    pub returns: InterfaceModReturn,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InterfaceModReturn {
    Count,
    Rows {
        #[serde(default)]
        fields: BTreeMap<String, InterfaceType>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterfaceRecordType {
    #[serde(default)]
    pub fields: BTreeMap<String, InterfaceType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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
        #[serde(default)]
        args: Vec<InterfaceType>,
    },
    Enum {
        name: String,
        #[serde(default)]
        args: Vec<InterfaceType>,
    },
    TypeParam {
        name: String,
    },
}

impl InterfaceType {
    pub fn unwrap_maybe(&self) -> &Self {
        match self {
            Self::Maybe { inner } => inner,
            other => other,
        }
    }

    pub fn is_maybe(&self) -> bool {
        matches!(self, Self::Maybe { .. })
    }
}

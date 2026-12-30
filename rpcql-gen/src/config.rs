use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub rust: RustConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RustConfig {
    pub client_name: Option<String>,
    pub postgres: RustDialectConfig,
    pub sqlite: RustDialectConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RustDialectConfig {
    /// Overrides mapping lowercase `rpcql` scalar names to Rust type paths.
    pub types: BTreeMap<String, String>,
}

impl Config {
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, String> {
        let path = match explicit_path {
            Some(p) => {
                if !p.exists() {
                    return Err(format!("config file `{}` not found", p.display()));
                }
                p
            }
            None => {
                let default = Path::new("rpcql-gen.toml");
                if !default.exists() {
                    return Ok(Self::default());
                }
                default
            }
        };
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config `{}`: {e}", path.display()))?;
        toml::from_str(&raw)
            .map_err(|e| format!("failed to parse config `{}`: {e}", path.display()))
    }

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured Rust type path.
    pub fn rust_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.rust.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "bool",
            "int" => "i64",
            "float8" => "f64",
            "text" => "String",
            "bytea" => "Vec<u8>",
            "uuid" => "uuid::Uuid",
            "numeric" => "rust_decimal::Decimal",
            "timestamp" => "chrono::NaiveDateTime",
            "timestamptz" => "chrono::DateTime<chrono::Utc>",
            "date" => "chrono::NaiveDate",
            "time" => "chrono::NaiveTime",
            "interval" => "String",
            "json" | "jsonb" => "serde_json::Value",
            "inet" => "std::net::IpAddr",
            _ => "String",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured Rust type path.
    pub fn rust_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.rust.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("bool"),
            "int" => Ok("i64"),
            "real" => Ok("f64"),
            "text" => Ok("String"),
            "blob" => Ok("Vec<u8>"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }
}

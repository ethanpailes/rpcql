use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub rust: RustConfig,
    pub go: GoConfig,
    pub python: PythonConfig,
    pub java: JavaConfig,
    pub kotlin: KotlinConfig,
    pub typescript: TypeScriptConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct TypeScriptConfig {
    pub client_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
    pub mariadb: DialectTypesConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, DialectTypesConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct KotlinConfig {
    pub client_name: Option<String>,
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
    pub mariadb: DialectTypesConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, DialectTypesConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct JavaConfig {
    pub client_name: Option<String>,
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
    pub mariadb: DialectTypesConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, DialectTypesConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct PythonConfig {
    pub client_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
    pub mariadb: DialectTypesConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, DialectTypesConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct GoConfig {
    pub client_name: Option<String>,
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
    pub mariadb: DialectTypesConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, DialectTypesConfig>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DialectTypesConfig {
    /// Overrides mapping lowercase `rpcql` scalar names to target-language type paths.
    pub types: BTreeMap<String, String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct RustConfig {
    pub client_name: Option<String>,
    pub postgres: RustDialectConfig,
    pub sqlite: RustDialectConfig,
    pub mysql: RustDialectConfig,
    pub mariadb: RustDialectConfig,
    #[allow(dead_code)]
    #[serde(flatten)]
    pub extra: BTreeMap<String, RustDialectConfig>,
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

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured Go type path.
    pub fn go_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.go.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "bool",
            "int" => "int64",
            "float8" => "float64",
            "text" => "string",
            "bytea" => "[]byte",
            "uuid" => "string",
            "numeric" => "string",
            "timestamp" => "string",
            "timestamptz" => "string",
            "date" => "string",
            "time" => "string",
            "interval" => "string",
            "json" | "jsonb" => "encoding/json.RawMessage",
            "inet" => "string",
            _ => "string",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured Go type path.
    pub fn go_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.go.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("bool"),
            "int" => Ok("int64"),
            "real" => Ok("float64"),
            "text" => Ok("string"),
            "blob" => Ok("[]byte"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured Python type path.
    pub fn python_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.python.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "bool",
            "int" => "int",
            "float8" => "float",
            "text" => "str",
            "bytea" => "bytes",
            "uuid" => "str",
            "numeric" => "str",
            "timestamp" => "str",
            "timestamptz" => "str",
            "date" => "str",
            "time" => "str",
            "interval" => "str",
            "json" | "jsonb" => "typing.Any",
            "inet" => "str",
            _ => "str",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured Python type path.
    pub fn python_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.python.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("bool"),
            "int" => Ok("int"),
            "real" => Ok("float"),
            "text" => Ok("str"),
            "blob" => Ok("bytes"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured Java type name.
    pub fn java_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.java.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "boolean",
            "int" => "long",
            "float8" => "double",
            "text" => "String",
            "bytea" => "byte[]",
            "uuid" => "String",
            "numeric" => "String",
            "timestamp" => "String",
            "timestamptz" => "String",
            "date" => "String",
            "time" => "String",
            "interval" => "String",
            "json" | "jsonb" => "String",
            "inet" => "String",
            _ => "String",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured Java type name.
    pub fn java_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.java.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("boolean"),
            "int" => Ok("long"),
            "real" => Ok("double"),
            "text" => Ok("String"),
            "blob" => Ok("byte[]"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured Kotlin type name.
    pub fn kotlin_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.kotlin.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "Boolean",
            "int" => "Long",
            "float8" => "Double",
            "text" => "String",
            "bytea" => "ByteArray",
            "uuid" => "String",
            "numeric" => "String",
            "timestamp" => "String",
            "timestamptz" => "String",
            "date" => "String",
            "time" => "String",
            "interval" => "String",
            "json" | "jsonb" => "String",
            "inet" => "String",
            _ => "String",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured Kotlin type name.
    pub fn kotlin_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.kotlin.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("Boolean"),
            "int" => Ok("Long"),
            "real" => Ok("Double"),
            "text" => Ok("String"),
            "blob" => Ok("ByteArray"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }

    /// Resolves a PostgreSQL `rpcql` scalar type to its configured TypeScript type name.
    pub fn ts_pg_scalar<'a>(&'a self, name: &'a str) -> &'a str {
        if let Some(custom) = self.typescript.postgres.types.get(name) {
            return custom.as_str();
        }
        match name {
            "bool" => "boolean",
            "int" => "number",
            "float8" => "number",
            "text" => "string",
            "bytea" => "Uint8Array",
            "uuid" => "string",
            "numeric" => "string",
            "timestamp" => "string",
            "timestamptz" => "string",
            "date" => "string",
            "time" => "string",
            "interval" => "string",
            "json" | "jsonb" => "unknown",
            "inet" => "string",
            _ => "string",
        }
    }

    /// Resolves a SQLite `rpcql` scalar type to its configured TypeScript type name.
    pub fn ts_sqlite_scalar<'a>(&'a self, name: &'a str) -> Result<&'a str, String> {
        if let Some(custom) = self.typescript.sqlite.types.get(name) {
            return Ok(custom.as_str());
        }
        match name {
            "bool" => Ok("boolean"),
            "int" => Ok("number"),
            "real" => Ok("number"),
            "text" => Ok("string"),
            "blob" => Ok("Uint8Array"),
            other => Err(format!("unsupported SQLite scalar type `{other}`")),
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured TypeScript type name.
    pub fn ts_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.typescript.mysql.types,
            &self.typescript.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "boolean",
            "int" | "float8" => "number",
            "blob" => "Uint8Array",
            "json" => "unknown",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | _ => "string",
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured Rust type path.
    pub fn rust_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.rust.mysql.types,
            &self.rust.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "bool",
            "int" => "i64",
            "float8" => "f64",
            "blob" => "Vec<u8>",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | "json" | _ => {
                "String"
            }
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured Go type path.
    pub fn go_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.go.mysql.types,
            &self.go.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "bool",
            "int" => "int64",
            "float8" => "float64",
            "blob" => "[]byte",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | "json" | _ => {
                "string"
            }
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured Python type path.
    pub fn python_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.python.mysql.types,
            &self.python.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "bool",
            "int" => "int",
            "float8" => "float",
            "blob" => "bytes",
            "json" => "typing.Any",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | _ => "str",
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured Java type name.
    pub fn java_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.java.mysql.types,
            &self.java.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "boolean",
            "int" => "long",
            "float8" => "double",
            "blob" => "byte[]",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | "json" | _ => {
                "String"
            }
        }
    }

    /// Resolves a MySQL/MariaDB `rpcql` scalar type to its configured Kotlin type name.
    pub fn kotlin_mysql_scalar(&self, dialect: &str, name: &str) -> &str {
        if let Some(custom) = lookup_mysql_override(
            dialect,
            name,
            &self.kotlin.mysql.types,
            &self.kotlin.mariadb.types,
        ) {
            return custom;
        }
        match name {
            "bool" => "Boolean",
            "int" => "Long",
            "float8" => "Double",
            "blob" => "ByteArray",
            "numeric" | "text" | "datetime" | "timestamp" | "date" | "time" | "json" | _ => {
                "String"
            }
        }
    }
}

fn lookup_mysql_override<'a>(
    dialect: &str,
    name: &str,
    mysql: &'a BTreeMap<String, String>,
    mariadb: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    if dialect == "mariadb"
        && let Some(custom) = mariadb.get(name)
    {
        return Some(custom.as_str());
    }
    mysql.get(name).map(String::as_str)
}

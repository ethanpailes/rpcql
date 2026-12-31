use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE_NAME: &str = "rpcql.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    Postgres,
    Sqlite,
    Mysql,
}

impl Dialect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
            Self::Mysql => "mysql",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Rust,
    Go,
    Python,
    Java,
    Kotlin,
    #[cfg_attr(feature = "cli", value(name = "typescript"))]
    TypeScript,
}

impl Lang {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Python => "python",
            Self::Java => "java",
            Self::Kotlin => "kotlin",
            Self::TypeScript => "typescript",
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Rust => "rs",
            Self::Go => "go",
            Self::Python => "py",
            Self::Java => "java",
            Self::Kotlin => "kt",
            Self::TypeScript => "ts",
        }
    }

    pub fn default_out_dir(self) -> &'static str {
        match self {
            Self::Rust => "src/rpcql",
            Self::Go => "internal/rpcql",
            Self::Python => "src/rpcql",
            Self::Java => "src/main/java/rpcql",
            Self::Kotlin => "src/main/kotlin/rpcql",
            Self::TypeScript => "src/rpcql",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub dialect: Dialect,
    #[serde(default = "default_schema")]
    pub schema: PathBuf,
    #[serde(default = "default_entry")]
    pub entry: PathBuf,
    #[serde(default)]
    pub postgres: PostgresConfig,
    #[serde(default)]
    pub codegen: CodegenConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PostgresConfig {
    pub sql_out: PathBuf,
    pub versioned: bool,
}

impl Default for PostgresConfig {
    fn default() -> Self {
        Self {
            sql_out: PathBuf::from("rpcql/sql"),
            versioned: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodegenConfig {
    pub lang: Lang,
    pub driver: Option<String>,
    pub out: Option<PathBuf>,
    pub rust: RustCodegenConfig,
    pub go: GoCodegenConfig,
    pub python: PythonCodegenConfig,
    pub java: JavaCodegenConfig,
    pub kotlin: KotlinCodegenConfig,
    pub typescript: TypeScriptCodegenConfig,
}

impl Default for CodegenConfig {
    fn default() -> Self {
        Self {
            lang: Lang::Rust,
            driver: None,
            out: None,
            rust: RustCodegenConfig::default(),
            go: GoCodegenConfig::default(),
            python: PythonCodegenConfig::default(),
            java: JavaCodegenConfig::default(),
            kotlin: KotlinCodegenConfig::default(),
            typescript: TypeScriptCodegenConfig::default(),
        }
    }
}

impl CodegenConfig {
    pub fn out_dir(&self) -> PathBuf {
        self.out
            .clone()
            .unwrap_or_else(|| PathBuf::from(self.lang.default_out_dir()))
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RustCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GoCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PythonCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JavaCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KotlinCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TypeScriptCodegenConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub postgres: DialectTypesConfig,
    pub sqlite: DialectTypesConfig,
    pub mysql: DialectTypesConfig,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DialectTypesConfig {
    pub types: BTreeMap<String, String>,
}

/// Wire format passed to `rpcql-gen --config <tmp>`.
#[derive(Serialize)]
struct GenToolConfig<'a> {
    rust: &'a RustCodegenConfig,
    go: &'a GoCodegenConfig,
    python: &'a PythonCodegenConfig,
    java: &'a JavaCodegenConfig,
    kotlin: &'a KotlinCodegenConfig,
    typescript: &'a TypeScriptCodegenConfig,
}

impl ProjectConfig {
    pub fn render_gen_config(&self) -> Result<String, String> {
        let cfg = GenToolConfig {
            rust: &self.codegen.rust,
            go: &self.codegen.go,
            python: &self.codegen.python,
            java: &self.codegen.java,
            kotlin: &self.codegen.kotlin,
            typescript: &self.codegen.typescript,
        };
        toml::to_string(&cfg)
            .map_err(|e| format!("failed to serialize codegen config: {e}"))
    }
}

fn default_schema() -> PathBuf {
    PathBuf::from("schema.sql")
}

fn default_entry() -> PathBuf {
    PathBuf::from("rpcql/queries.rpcql")
}

pub struct LoadedProject {
    pub root: PathBuf,
    pub config: ProjectConfig,
}

impl LoadedProject {
    pub fn resolve(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        }
    }
}

pub fn load_project(explicit_config: Option<&Path>) -> Result<LoadedProject, String> {
    let config_path = match explicit_config {
        Some(p) => {
            if !p.is_file() {
                return Err(format!("config file `{}` not found", p.display()));
            }
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::env::current_dir()
                    .map_err(|e| format!("failed to determine current directory: {e}"))?
                    .join(p)
            }
        }
        None => discover_config()?,
    };
    load_project_file(&config_path)
}

/// Discovers `rpcql.toml` walking upward from `start` (a file or directory) and loads it.
pub fn load_project_from(start: &Path) -> Result<LoadedProject, String> {
    let config_path = discover_config_from(start)?;
    load_project_file(&config_path)
}

/// Loads a `LoadedProject` directly from an `rpcql.toml` file path.
pub fn load_project_file(config_path: &Path) -> Result<LoadedProject, String> {
    let raw = fs::read_to_string(config_path)
        .map_err(|e| format!("failed to read `{}`: {e}", config_path.display()))?;
    let config: ProjectConfig = toml::from_str(&raw)
        .map_err(|e| format!("failed to parse `{}`: {e}", config_path.display()))?;

    let root = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    Ok(LoadedProject { root, config })
}

/// Walks upward from `start` (a file or directory) to locate the nearest `rpcql.toml`.
pub fn discover_config_from(start: &Path) -> Result<PathBuf, String> {
    let base = if start.is_file() {
        start.parent().unwrap_or(start)
    } else {
        start
    };
    for dir in base.ancestors() {
        let candidate = dir.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "could not find `{CONFIG_FILE_NAME}` in `{}` or any parent directory (run `rpcql init` to create one)",
        base.display()
    ))
}

fn discover_config() -> Result<PathBuf, String> {
    let start = std::env::current_dir()
        .map_err(|e| format!("failed to determine current directory: {e}"))?;
    discover_config_from(&start)
}

pub fn render_init_template(
    dialect: Dialect,
    lang: Lang,
    schema: &str,
    driver: Option<&str>,
) -> String {
    let schema_lit = toml::Value::String(schema.to_string()).to_string();
    let driver_line = match driver {
        Some(d) => format!("driver = {}", toml::Value::String(d.to_string())),
        None => match (lang, dialect) {
            (Lang::Rust, Dialect::Postgres) => {
                "# driver = \"tokio-postgres\" # options: tokio-postgres, postgres, sqlx".to_string()
            }
            (Lang::Rust, Dialect::Sqlite) => "# driver = \"rusqlite\"".to_string(),
            (Lang::Go, Dialect::Postgres) => {
                "# driver = \"pgx\" # options: pgx, database-sql".to_string()
            }
            (Lang::Go, Dialect::Sqlite) => "# driver = \"rpcql-sqlite\"".to_string(),
            (Lang::Python, Dialect::Postgres) => {
                "# driver = \"psycopg\" # options: psycopg, psycopg-async".to_string()
            }
            (Lang::Python, Dialect::Sqlite) => "# driver = \"rpcql-sqlite\"".to_string(),
            (Lang::Java, Dialect::Postgres) => "# driver = \"jdbc\"".to_string(),
            (Lang::Java, Dialect::Sqlite) => "# driver = \"rpcql-sqlite\"".to_string(),
            (Lang::Kotlin, Dialect::Postgres) => "# driver = \"jdbc\"".to_string(),
            (Lang::Kotlin, Dialect::Sqlite) => "# driver = \"rpcql-sqlite\"".to_string(),
            (Lang::TypeScript, Dialect::Postgres) => "# driver = \"pg\"".to_string(),
            (Lang::TypeScript, Dialect::Sqlite) => "# driver = \"rpcql-sqlite\"".to_string(),
            (Lang::Rust, Dialect::Mysql) => "# driver = \"rpcql-mysql\"".to_string(),
            (Lang::Go, Dialect::Mysql) => "# driver = \"database-sql\"".to_string(),
            (Lang::Python, Dialect::Mysql) => "# driver = \"dbapi\"".to_string(),
            (Lang::Java, Dialect::Mysql) => "# driver = \"jdbc\"".to_string(),
            (Lang::Kotlin, Dialect::Mysql) => "# driver = \"jdbc\"".to_string(),
            (Lang::TypeScript, Dialect::Mysql) => "# driver = \"mysql2\"".to_string(),
        },
    };
    let postgres_section = match dialect {
        Dialect::Postgres => "\
[postgres]
sql_out = \"rpcql/sql\"
versioned = true

",
        Dialect::Sqlite | Dialect::Mysql => "",
    };

    let example_type = match (lang, dialect) {
        (Lang::Rust, Dialect::Postgres) => "uuid = \"uuid::Uuid\"",
        (Lang::Rust, Dialect::Sqlite) => "blob = \"bytes::Bytes\"",
        (Lang::Go, Dialect::Postgres) => "uuid = \"github.com/google/uuid.UUID\"",
        (Lang::Go, Dialect::Sqlite) => "text = \"string\"",
        (Lang::Python, Dialect::Postgres) => "uuid = \"uuid.UUID\"",
        (Lang::Python, Dialect::Sqlite) => "text = \"str\"",
        (Lang::Java, Dialect::Postgres) => "uuid = \"java.util.UUID\"",
        (Lang::Java, Dialect::Sqlite) => "text = \"String\"",
        (Lang::Kotlin, Dialect::Postgres) => "uuid = \"java.util.UUID\"",
        (Lang::Kotlin, Dialect::Sqlite) => "text = \"String\"",
        (Lang::TypeScript, Dialect::Postgres) => "int = \"bigint\"",
        (Lang::TypeScript, Dialect::Sqlite) => "int = \"bigint\"",
        (Lang::Rust, Dialect::Mysql) => "blob = \"Vec<u8>\"",
        (Lang::Go, Dialect::Mysql) => "text = \"string\"",
        (Lang::Python, Dialect::Mysql) => "text = \"str\"",
        (Lang::Java, Dialect::Mysql) => "text = \"String\"",
        (Lang::Kotlin, Dialect::Mysql) => "text = \"String\"",
        (Lang::TypeScript, Dialect::Mysql) => "int = \"bigint\"",
    };

    format!(
        "\
dialect = \"{dialect}\"
schema = {schema_lit}
entry = \"rpcql/queries.rpcql\"

{postgres_section}[codegen]
lang = \"{lang}\"
{driver_line}
# out = \"{default_out}\"

# Optional language-specific settings (forwarded to rpcql-gen):
# [codegen.{lang}]
# client_name = \"MyClient\"
# [codegen.{lang}.{dialect}.types]
# {example_type}
",
        dialect = dialect.as_str(),
        lang = lang.as_str(),
        default_out = lang.default_out_dir(),
    )
}

use crate::config::Config;
use crate::interface::InterfaceSchema;

pub struct GenContext<'a> {
    pub module_name: &'a str,
    pub client_name_override: Option<&'a str>,
    pub package_name_override: Option<&'a str>,
    pub interface: &'a InterfaceSchema,
    /// Raw `.rpcqlc` JSON (used by embedded backends like SQLite).
    pub module_json: Option<&'a str>,
    pub driver: &'a str,
    pub pg_schema: &'a str,
    pub config: &'a Config,
}

pub trait LanguageBackend {
    fn name(&self) -> &'static str;
    fn default_driver(&self, dialect: &str) -> Result<&'static str, String>;
    fn generate(&self, ctx: &GenContext<'_>) -> Result<String, String>;
}

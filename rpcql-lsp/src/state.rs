use crate::util::{span_to_range, uri_to_path};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};
use rpcql::config::{Dialect as ConfigDialect, discover_config_from, load_project_file};
use rpcql_compiler::AnalysisOutput;
use rpcql_core::{Catalog, Dialect, LineIndex, MockDialect, load_catalog_from_ddl_files};
use rpcql_mysql::MysqlDialect;
use rpcql_pg::PgDialect;
use rpcql_sqlite::SqliteDialect;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialectKind {
    Sqlite,
    Postgres,
    Mysql,
    Mock,
}

impl DialectKind {
    pub fn as_dialect(self) -> &'static dyn Dialect {
        static SQLITE: SqliteDialect = SqliteDialect;
        static PG: PgDialect = PgDialect;
        static MYSQL: MysqlDialect = MysqlDialect;
        static MOCK: MockDialect = MockDialect;
        match self {
            Self::Sqlite => &SQLITE,
            Self::Postgres => &PG,
            Self::Mysql => &MYSQL,
            Self::Mock => &MOCK,
        }
    }

    pub fn analyze(self, source: &str, catalog: &Catalog) -> AnalysisOutput {
        match self {
            Self::Sqlite => rpcql_compiler::analyze(source, catalog, &SqliteDialect),
            Self::Postgres => rpcql_compiler::analyze(source, catalog, &PgDialect),
            Self::Mysql => rpcql_compiler::analyze(source, catalog, &MysqlDialect),
            Self::Mock => rpcql_compiler::analyze(source, catalog, &MockDialect),
        }
    }
}

impl From<ConfigDialect> for DialectKind {
    fn from(value: ConfigDialect) -> Self {
        match value {
            ConfigDialect::Sqlite => Self::Sqlite,
            ConfigDialect::Postgres => Self::Postgres,
            ConfigDialect::Mysql => Self::Mysql,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProjectEntry {
    pub config_path: PathBuf,
    pub config_mtime: Option<SystemTime>,
    pub schema_path: Option<PathBuf>,
    pub schema_mtime: Option<SystemTime>,
    pub dialect: DialectKind,
    pub catalog: Catalog,
    pub schema_text: Option<String>,
    pub load_error: Option<String>,
}

pub struct Document {
    pub uri: Uri,
    pub version: i32,
    pub text: String,
    pub line_index: LineIndex,
    pub analysis: AnalysisOutput,
    pub dialect: DialectKind,
    pub catalog: Catalog,
    pub schema_path: Option<PathBuf>,
    pub schema_text: Option<String>,
    pub project_error: Option<String>,
}

#[derive(Default)]
pub struct WorldState {
    pub documents: HashMap<Uri, Document>,
    projects: HashMap<PathBuf, ProjectEntry>,
}

impl WorldState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, uri: &Uri) -> Option<&Document> {
        self.documents.get(uri)
    }

    pub fn open_doc(&mut self, uri: Uri, version: i32, text: String) -> Vec<(Uri, Vec<Diagnostic>)> {
        let doc = self.build_document(uri.clone(), version, text);
        let diags = diagnostics_for(&doc);
        self.documents.insert(uri.clone(), doc);
        vec![(uri, diags)]
    }

    pub fn update_doc(
        &mut self,
        uri: &Uri,
        version: i32,
        text: String,
    ) -> Vec<(Uri, Vec<Diagnostic>)> {
        let doc = self.build_document(uri.clone(), version, text);
        let diags = diagnostics_for(&doc);
        self.documents.insert(uri.clone(), doc);
        vec![(uri.clone(), diags)]
    }

    pub fn save_doc(&mut self, uri: &Uri) -> Vec<(Uri, Vec<Diagnostic>)> {
        let Some(existing) = self.documents.get(uri) else {
            return Vec::new();
        };
        let version = existing.version;
        let text = existing.text.clone();
        self.update_doc(uri, version, text)
    }

    pub fn close_doc(&mut self, uri: &Uri) -> Vec<(Uri, Vec<Diagnostic>)> {
        self.documents.remove(uri);
        vec![(uri.clone(), Vec::new())]
    }

    /// Re-analyzes open documents affected by external edits to `rpcql.toml` or `schema.sql`.
    pub fn on_watched_files_changed(&mut self, uris: &[Uri]) -> Vec<(Uri, Vec<Diagnostic>)> {
        let mut invalidated_any = false;
        for uri in uris {
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let is_config_or_schema = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == rpcql::config::CONFIG_FILE_NAME || n.ends_with(".sql"));
            if is_config_or_schema {
                invalidated_any = true;
            }
        }
        if !invalidated_any {
            return Vec::new();
        }
        // Refresh cached projects lazily via mtime check (and also clear mtime if watcher fired).
        for entry in self.projects.values_mut() {
            entry.config_mtime = None;
            entry.schema_mtime = None;
        }
        let open: Vec<(Uri, i32, String)> = self
            .documents
            .values()
            .map(|d| (d.uri.clone(), d.version, d.text.clone()))
            .collect();
        let mut out = Vec::with_capacity(open.len());
        for (uri, version, text) in open {
            out.extend(self.update_doc(&uri, version, text));
        }
        out
    }

    fn build_document(&mut self, uri: Uri, version: i32, text: String) -> Document {
        let (dialect, catalog, schema_path, schema_text, project_error) = match uri_to_path(&uri) {
            Some(file_path) => self.resolve_project_for(&file_path),
            None => (DialectKind::Mock, Catalog::new(), None, None, None),
        };
        let line_index = LineIndex::new(&text);
        let analysis = dialect.analyze(&text, &catalog);
        Document {
            uri,
            version,
            text,
            line_index,
            analysis,
            dialect,
            catalog,
            schema_path,
            schema_text,
            project_error,
        }
    }

    fn resolve_project_for(
        &mut self,
        file_path: &Path,
    ) -> (DialectKind, Catalog, Option<PathBuf>, Option<String>, Option<String>) {
        let Ok(config_path) = discover_config_from(file_path) else {
            return (DialectKind::Mock, Catalog::new(), None, None, None);
        };
        let cur_cfg_mtime = file_mtime(&config_path);
        let needs_reload = match self.projects.get(&config_path) {
            None => true,
            Some(entry) => {
                if entry.config_mtime != cur_cfg_mtime || cur_cfg_mtime.is_none() {
                    true
                } else if let Some(sp) = &entry.schema_path {
                    let cur_schema_mtime = file_mtime(sp);
                    entry.schema_mtime != cur_schema_mtime || cur_schema_mtime.is_none()
                } else {
                    false
                }
            }
        };

        if needs_reload {
            let prev = self.projects.get(&config_path).cloned();
            let entry = load_project_entry(&config_path, prev.as_ref());
            self.projects.insert(config_path.clone(), entry);
        }

        let entry = &self.projects[&config_path];
        (
            entry.dialect,
            entry.catalog.clone(),
            entry.schema_path.clone(),
            entry.schema_text.clone(),
            entry.load_error.clone(),
        )
    }
}

fn load_project_entry(config_path: &Path, prev: Option<&ProjectEntry>) -> ProjectEntry {
    let config_mtime = file_mtime(config_path);
    match load_project_file(config_path) {
        Err(err) => ProjectEntry {
            config_path: config_path.to_path_buf(),
            config_mtime,
            schema_path: prev.and_then(|p| p.schema_path.clone()),
            schema_mtime: prev.and_then(|p| p.schema_mtime),
            dialect: prev.map(|p| p.dialect).unwrap_or(DialectKind::Mock),
            catalog: prev.map(|p| p.catalog.clone()).unwrap_or_default(),
            schema_text: prev.and_then(|p| p.schema_text.clone()),
            load_error: Some(err),
        },
        Ok(loaded) => {
            let dialect = DialectKind::from(loaded.config.dialect);
            let schema_path = loaded.resolve(&loaded.config.schema);
            let schema_mtime = file_mtime(&schema_path);
            let schema_text = fs::read_to_string(&schema_path).ok();
            match load_catalog_from_ddl_files(std::slice::from_ref(&schema_path), dialect.as_dialect())
            {
                Ok(catalog) => ProjectEntry {
                    config_path: config_path.to_path_buf(),
                    config_mtime,
                    schema_path: Some(schema_path),
                    schema_mtime,
                    dialect,
                    catalog,
                    schema_text,
                    load_error: None,
                },
                Err(err) => ProjectEntry {
                    config_path: config_path.to_path_buf(),
                    config_mtime,
                    schema_path: Some(schema_path),
                    schema_mtime,
                    dialect,
                    // Keep the last valid catalog so hover/completions remain usable while editing schema.sql.
                    catalog: prev.map(|p| p.catalog.clone()).unwrap_or_default(),
                    schema_text: schema_text.or_else(|| prev.and_then(|p| p.schema_text.clone())),
                    load_error: Some(err),
                },
            }
        }
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

pub fn diagnostics_for(doc: &Document) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if let Some(err) = &doc.project_error {
        out.push(Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("rpcql".to_string()),
            message: err.clone(),
            ..Diagnostic::default()
        });
    }
    for diag in &doc.analysis.diagnostics {
        let mut message = diag.message.clone();
        for note in &diag.notes {
            message.push_str("\nnote: ");
            message.push_str(note);
        }
        out.push(Diagnostic {
            range: span_to_range(&doc.line_index, &doc.text, diag.span),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("rpcql".to_string()),
            message,
            ..Diagnostic::default()
        });
    }
    out
}

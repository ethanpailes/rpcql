use crate::util::{span_to_range, uri_to_path};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};
use rpcql::config::{Dialect as ConfigDialect, discover_config_from, load_project_file};
use rpcql_compiler::{AnalysisOutput, FsModuleLoader, ModuleLoader};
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

    pub fn analyze_with_loader(
        self,
        root_path: Vec<String>,
        source: &str,
        loader: &dyn ModuleLoader,
        catalog: &Catalog,
    ) -> AnalysisOutput {
        match self {
            Self::Sqlite => {
                rpcql_compiler::analyze_with_loader(root_path, source, loader, catalog, &SqliteDialect)
            }
            Self::Postgres => {
                rpcql_compiler::analyze_with_loader(root_path, source, loader, catalog, &PgDialect)
            }
            Self::Mysql => {
                rpcql_compiler::analyze_with_loader(root_path, source, loader, catalog, &MysqlDialect)
            }
            Self::Mock => {
                rpcql_compiler::analyze_with_loader(root_path, source, loader, catalog, &MockDialect)
            }
        }
    }
}

struct OverlayModuleLoader {
    fs: Option<FsModuleLoader>,
    open_by_path: HashMap<PathBuf, String>,
}

impl ModuleLoader for OverlayModuleLoader {
    fn load_module(&self, path: &[String]) -> Option<Result<String, String>> {
        let fs_loader = self.fs.as_ref()?;
        let file = fs_loader.resolve_path(path)?;
        if let Some(text) = self.open_by_path.get(&file) {
            return Some(Ok(text.clone()));
        }
        fs_loader.load_module(path)
    }

    fn module_exists(&self, path: &[String]) -> bool {
        let Some(fs_loader) = self.fs.as_ref() else {
            return false;
        };
        let Some(file) = fs_loader.resolve_path(path) else {
            return false;
        };
        self.open_by_path.contains_key(&file) || fs_loader.module_exists(path)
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
    pub entry_path: Option<PathBuf>,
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
    pub module_root: Option<PathBuf>,
    pub module_path: Vec<String>,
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
        let root = doc.module_root.clone();
        let diags = diagnostics_for(&doc);
        self.documents.insert(uri.clone(), doc);
        let mut out = vec![(uri.clone(), diags)];
        out.extend(self.reanalyze_siblings(&uri, root.as_deref()));
        out
    }

    pub fn update_doc(
        &mut self,
        uri: &Uri,
        version: i32,
        text: String,
    ) -> Vec<(Uri, Vec<Diagnostic>)> {
        let doc = self.build_document(uri.clone(), version, text);
        let root = doc.module_root.clone();
        let diags = diagnostics_for(&doc);
        self.documents.insert(uri.clone(), doc);
        let mut out = vec![(uri.clone(), diags)];
        out.extend(self.reanalyze_siblings(uri, root.as_deref()));
        out
    }

    fn reanalyze_siblings(
        &mut self,
        changed_uri: &Uri,
        module_root: Option<&Path>,
    ) -> Vec<(Uri, Vec<Diagnostic>)> {
        let Some(root) = module_root else {
            return Vec::new();
        };
        let siblings: Vec<(Uri, i32, String)> = self
            .documents
            .values()
            .filter(|d| &d.uri != changed_uri && d.module_root.as_deref() == Some(root))
            .map(|d| (d.uri.clone(), d.version, d.text.clone()))
            .collect();
        let mut out = Vec::with_capacity(siblings.len());
        for (uri, version, text) in siblings {
            let doc = self.build_document(uri.clone(), version, text);
            let diags = diagnostics_for(&doc);
            self.documents.insert(uri.clone(), doc);
            out.push((uri, diags));
        }
        out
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
        let file_path = uri_to_path(&uri);
        let (dialect, catalog, entry_path, schema_path, schema_text, project_error) =
            match &file_path {
                Some(fp) => self.resolve_project_for(fp),
                None => (DialectKind::Mock, Catalog::new(), None, None, None, None),
            };
        let module_root = entry_path
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| {
                file_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
            });
        let module_path = compute_module_path(
            file_path.as_deref(),
            entry_path.as_deref(),
            module_root.as_deref(),
        );
        let mut open_by_path = HashMap::new();
        for d in self.documents.values() {
            if let Some(p) = uri_to_path(&d.uri) {
                open_by_path.insert(p, d.text.clone());
            }
        }
        if let Some(fp) = &file_path {
            open_by_path.insert(fp.clone(), text.clone());
        }
        let loader = OverlayModuleLoader {
            fs: module_root.as_ref().map(FsModuleLoader::new),
            open_by_path,
        };
        let line_index = LineIndex::new(&text);
        let analysis =
            dialect.analyze_with_loader(module_path.clone(), &text, &loader, &catalog);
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
            module_root,
            module_path,
            project_error,
        }
    }

    fn resolve_project_for(
        &mut self,
        file_path: &Path,
    ) -> (
        DialectKind,
        Catalog,
        Option<PathBuf>,
        Option<PathBuf>,
        Option<String>,
        Option<String>,
    ) {
        let Ok(config_path) = discover_config_from(file_path) else {
            return (DialectKind::Mock, Catalog::new(), None, None, None, None);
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
            entry.entry_path.clone(),
            entry.schema_path.clone(),
            entry.schema_text.clone(),
            entry.load_error.clone(),
        )
    }
}

fn compute_module_path(
    file_path: Option<&Path>,
    entry_path: Option<&Path>,
    module_root: Option<&Path>,
) -> Vec<String> {
    let (Some(fp), Some(root)) = (file_path, module_root) else {
        return Vec::new();
    };
    if entry_path.is_some_and(|ep| ep == fp) {
        return Vec::new();
    }
    let Ok(rel) = fp.strip_prefix(root) else {
        return Vec::new();
    };
    let mut segs: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(last) = segs.last_mut()
        && let Some(stem) = last.strip_suffix(".rpcql")
    {
        *last = stem.to_string();
    }
    segs
}

fn load_project_entry(config_path: &Path, prev: Option<&ProjectEntry>) -> ProjectEntry {
    let config_mtime = file_mtime(config_path);
    match load_project_file(config_path) {
        Err(err) => ProjectEntry {
            config_path: config_path.to_path_buf(),
            config_mtime,
            entry_path: prev.and_then(|p| p.entry_path.clone()),
            schema_path: prev.and_then(|p| p.schema_path.clone()),
            schema_mtime: prev.and_then(|p| p.schema_mtime),
            dialect: prev.map(|p| p.dialect).unwrap_or(DialectKind::Mock),
            catalog: prev.map(|p| p.catalog.clone()).unwrap_or_default(),
            schema_text: prev.and_then(|p| p.schema_text.clone()),
            load_error: Some(err),
        },
        Ok(loaded) => {
            let dialect = DialectKind::from(loaded.config.dialect);
            let entry_path = Some(loaded.resolve(&loaded.config.entry));
            let schema_path = loaded.resolve(&loaded.config.schema);
            let schema_mtime = file_mtime(&schema_path);
            let schema_text = fs::read_to_string(&schema_path).ok();
            match load_catalog_from_ddl_files(std::slice::from_ref(&schema_path), dialect.as_dialect())
            {
                Ok(catalog) => ProjectEntry {
                    config_path: config_path.to_path_buf(),
                    config_mtime,
                    entry_path,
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
                    entry_path,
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
        let diag_mod = diag.module.as_deref().unwrap_or(&[]);
        if diag_mod != doc.module_path.as_slice() {
            continue;
        }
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

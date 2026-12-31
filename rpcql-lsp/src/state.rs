use crate::util::{path_to_uri, span_to_range, uri_to_path};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};
use rpcql::config::{discover_config_from, load_project_file};
use rpcql_compiler::semantics::Symbol;
use rpcql_compiler::{AnalysisOutput, FsModuleLoader, ModuleLoader};
use rpcql_core::{
    Backend, Catalog, Dialect, LineIndex, MockDialect, StructId, SubprocessBackend,
    load_catalog_from_ddl_files, load_catalog_from_json_file,
};
use rpcql_mysql::{MariadbDialect, MysqlDialect};
use rpcql_pg::PgDialect;
use rpcql_sqlite::SqliteDialect;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Clone)]
pub enum DialectKind {
    Sqlite,
    Postgres,
    Mysql,
    Mariadb,
    Mock,
    External(Arc<SubprocessBackend>),
}

impl std::fmt::Debug for DialectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_dialect().name())
    }
}

impl DialectKind {
    pub fn resolve(name: &str, backend_bin: Option<&Path>) -> Result<Self, String> {
        if let Some(bin) = backend_bin {
            return Ok(Self::External(Arc::new(SubprocessBackend::spawn(name, bin)?)));
        }
        match name {
            "sqlite" => Ok(Self::Sqlite),
            "postgres" => Ok(Self::Postgres),
            "mysql" => Ok(Self::Mysql),
            "mariadb" => Ok(Self::Mariadb),
            "mock" => Ok(Self::Mock),
            other => Err(format!(
                "unknown dialect `{other}` (built-in dialects: sqlite, postgres, mysql, mariadb; set `backend = \"<path>\"` in `rpcql.toml` for an external backend)"
            )),
        }
    }

    pub fn as_dialect(&self) -> &dyn Dialect {
        static SQLITE: SqliteDialect = SqliteDialect;
        static PG: PgDialect = PgDialect;
        static MYSQL: MysqlDialect = MysqlDialect;
        static MARIADB: MariadbDialect = MariadbDialect;
        static MOCK: MockDialect = MockDialect;
        match self {
            Self::Sqlite => &SQLITE,
            Self::Postgres => &PG,
            Self::Mysql => &MYSQL,
            Self::Mariadb => &MARIADB,
            Self::Mock => &MOCK,
            Self::External(backend) => backend.dialect(),
        }
    }

    pub fn analyze_with_loader(
        &self,
        root_path: Vec<String>,
        source: &str,
        loader: &dyn ModuleLoader,
        catalog: &Catalog,
    ) -> AnalysisOutput {
        rpcql_compiler::analyze_with_loader(root_path, source, loader, catalog, self.as_dialect())
    }
}

struct OverlayModuleLoader {
    fs: Option<FsModuleLoader>,
    open_by_path: Arc<HashMap<PathBuf, String>>,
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
    pub entry_path: Option<PathBuf>,
    pub module_root: Option<PathBuf>,
    pub module_path: Vec<String>,
    pub project_error: Option<String>,
    pub overlays: Arc<HashMap<PathBuf, String>>,
    external_cache: Mutex<HashMap<Vec<String>, Option<Arc<AnalysisOutput>>>>,
}

impl Document {
    pub fn is_defining_module(&self, sym: &Symbol) -> bool {
        self.module_path.as_slice() == sym.module.as_deref().unwrap_or(&[])
    }

    pub fn read_module_source(&self, mod_path: &[String]) -> Option<(PathBuf, String)> {
        let root = self.module_root.as_deref()?;
        if mod_path.is_empty() {
            return None;
        }
        let target_path = FsModuleLoader::new(root).resolve_path(mod_path)?;
        let text = self
            .overlays
            .get(&target_path)
            .cloned()
            .or_else(|| fs::read_to_string(&target_path).ok())?;
        Some((target_path, text))
    }

    pub fn analyze_external_module(&self, mod_path: &[String]) -> Option<Arc<AnalysisOutput>> {
        if mod_path.is_empty() || mod_path == self.module_path.as_slice() {
            return None;
        }
        if let Ok(cache) = self.external_cache.lock()
            && let Some(cached) = cache.get(mod_path)
        {
            return cached.clone();
        }
        let computed = self.read_module_source(mod_path).map(|(_, text)| {
            let loader = OverlayModuleLoader {
                fs: self.module_root.as_deref().map(FsModuleLoader::new),
                open_by_path: Arc::clone(&self.overlays),
            };
            Arc::new(self.dialect.analyze_with_loader(
                mod_path.to_vec(),
                &text,
                &loader,
                &self.catalog,
            ))
        });
        if let Ok(mut cache) = self.external_cache.lock() {
            cache.insert(mod_path.to_vec(), computed.clone());
        }
        computed
    }

    /// Resolves the defining module path for a `StructId` when a local struct shares a name
    /// with an imported struct, matching the checker's topological `StructId` assignment order.
    pub fn resolve_struct_module_by_id(&self, target: StructId) -> Option<Vec<String>> {
        let root = self.module_root.as_deref()?;
        let loader = OverlayModuleLoader {
            fs: Some(FsModuleLoader::new(root)),
            open_by_path: Arc::clone(&self.overlays),
        };
        let graph = rpcql_compiler::loader::load_graph_for(
            self.module_path.clone(),
            &self.text,
            &loader,
        );
        let mut next_id = 0u32;
        for mod_path in &graph.topo_order {
            let Some(loaded) = graph.modules.get(mod_path) else {
                continue;
            };
            for item in &loaded.program.items {
                if matches!(item, rpcql_compiler::ast::Item::Struct(_)) {
                    if next_id == target.0 {
                        return Some(mod_path.clone());
                    }
                    next_id += 1;
                }
            }
        }
        None
    }
}

pub enum DocRef<'a> {
    Open(&'a Document),
    Loaded(Box<Document>),
}

impl Deref for DocRef<'_> {
    type Target = Document;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Open(doc) => doc,
            Self::Loaded(doc) => doc,
        }
    }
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

    /// Returns all `.rpcql` documents in the same project (`module_root`) as `anchor`,
    /// combining already-open in-memory buffers with closed `.rpcql` files on disk.
    /// When `target` is provided, closed files that neither define `target` nor contain
    /// its leaf identifier are skipped as a fast pre-filter.
    pub fn project_documents<'a>(
        &'a self,
        anchor: &'a Document,
        target: Option<&Symbol>,
    ) -> Vec<DocRef<'a>> {
        let Some(root) = anchor.module_root.as_deref() else {
            return vec![DocRef::Open(anchor)];
        };

        let mut open_by_path: HashMap<PathBuf, &'a Document> = HashMap::new();
        let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
        for doc in self.documents.values() {
            if doc.module_root.as_deref() == Some(root)
                && let Some(path) = uri_to_path(&doc.uri)
            {
                paths.insert(path.clone());
                open_by_path.insert(path, doc);
            }
        }
        if let Some(anchor_path) = uri_to_path(&anchor.uri) {
            paths.insert(anchor_path.clone());
            open_by_path.entry(anchor_path).or_insert(anchor);
        }
        collect_rpcql_files(root, &mut paths);

        let loader = self.build_overlay_loader(Some(root), None);
        let needle = target.map(|sym| sym.name.rsplit("::").next().unwrap_or(&sym.name));
        let target_mod = target.map(|sym| sym.module.as_deref().unwrap_or(&[]));

        let mut out = Vec::with_capacity(paths.len());
        let mut saw_anchor = false;
        for path in paths {
            if let Some(&open_doc) = open_by_path.get(&path) {
                if open_doc.uri == anchor.uri {
                    saw_anchor = true;
                }
                out.push(DocRef::Open(open_doc));
                continue;
            }
            let module_path = compute_module_path(Some(&path), Some(root));
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(needle) = needle {
                let is_def_mod = target_mod.is_some_and(|tm| tm == module_path.as_slice());
                if !is_def_mod && !text.contains(needle) {
                    continue;
                }
            }
            let Some(uri) = path_to_uri(&path) else {
                continue;
            };
            let line_index = LineIndex::new(&text);
            let analysis = anchor.dialect.analyze_with_loader(
                module_path.clone(),
                &text,
                &loader,
                &anchor.catalog,
            );
            out.push(DocRef::Loaded(Box::new(Document {
                uri,
                version: 0,
                text,
                line_index,
                analysis,
                dialect: anchor.dialect.clone(),
                catalog: anchor.catalog.clone(),
                schema_path: anchor.schema_path.clone(),
                schema_text: anchor.schema_text.clone(),
                entry_path: anchor.entry_path.clone(),
                module_root: anchor.module_root.clone(),
                module_path,
                project_error: None,
                overlays: Arc::clone(&loader.open_by_path),
                external_cache: Mutex::new(HashMap::new()),
            })));
        }
        if !saw_anchor {
            out.insert(0, DocRef::Open(anchor));
        }
        out
    }

    fn build_overlay_loader(
        &self,
        module_root: Option<&Path>,
        extra: Option<(&Path, &str)>,
    ) -> OverlayModuleLoader {
        let mut open_by_path = HashMap::new();
        for d in self.documents.values() {
            if let Some(p) = uri_to_path(&d.uri) {
                open_by_path.insert(p, d.text.clone());
            }
        }
        if let Some((fp, text)) = extra {
            open_by_path.insert(fp.to_path_buf(), text.to_string());
        }
        OverlayModuleLoader {
            fs: module_root.map(FsModuleLoader::new),
            open_by_path: Arc::new(open_by_path),
        }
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
        let root = self.documents.remove(uri).and_then(|d| d.module_root);
        let mut out = vec![(uri.clone(), Vec::new())];
        out.extend(self.reanalyze_siblings(uri, root.as_deref()));
        out
    }

    /// Re-analyzes open documents affected by external edits to `rpcql.toml`, schema files,
    /// or closed `.rpcql` modules on disk.
    pub fn on_watched_files_changed(&mut self, uris: &[Uri]) -> Vec<(Uri, Vec<Diagnostic>)> {
        let mut invalidated_project = false;
        let mut changed_rpcql: Vec<PathBuf> = Vec::new();
        for uri in uris {
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let file_name = path.file_name().and_then(|n| n.to_str());
            let ext = path.extension().and_then(|e| e.to_str());
            let is_config_or_schema = file_name == Some(rpcql::config::CONFIG_FILE_NAME)
                || ext.is_some_and(|e| e.eq_ignore_ascii_case("sql"))
                || self
                    .projects
                    .values()
                    .any(|p| p.schema_path.as_deref() == Some(path.as_path()));
            if is_config_or_schema {
                invalidated_project = true;
            } else if ext.is_some_and(|e| e.eq_ignore_ascii_case("rpcql"))
                && !self
                    .documents
                    .keys()
                    .any(|u| uri_to_path(u).as_deref() == Some(path.as_path()))
            {
                changed_rpcql.push(path);
            }
        }
        if !invalidated_project && changed_rpcql.is_empty() {
            return Vec::new();
        }
        if invalidated_project {
            // Refresh cached projects lazily via mtime check (and also clear mtime if watcher fired).
            for entry in self.projects.values_mut() {
                entry.config_mtime = None;
                entry.schema_mtime = None;
            }
        }
        let open: Vec<(Uri, i32, String)> = self
            .documents
            .values()
            .filter(|d| {
                invalidated_project
                    || d.module_root
                        .as_deref()
                        .is_some_and(|r| changed_rpcql.iter().any(|p| p.starts_with(r)))
            })
            .map(|d| (d.uri.clone(), d.version, d.text.clone()))
            .collect();
        let mut out = Vec::with_capacity(open.len());
        for (uri, version, text) in open {
            let doc = self.build_document(uri.clone(), version, text);
            let diags = diagnostics_for(&doc);
            self.documents.insert(uri.clone(), doc);
            out.push((uri, diags));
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
        let module_path = compute_module_path(file_path.as_deref(), module_root.as_deref());
        let loader = self.build_overlay_loader(
            module_root.as_deref(),
            file_path.as_deref().map(|fp| (fp, text.as_str())),
        );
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
            entry_path,
            module_root,
            module_path,
            project_error,
            overlays: Arc::clone(&loader.open_by_path),
            external_cache: Mutex::new(HashMap::new()),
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
            entry.dialect.clone(),
            entry.catalog.clone(),
            entry.entry_path.clone(),
            entry.schema_path.clone(),
            entry.schema_text.clone(),
            entry.load_error.clone(),
        )
    }
}

fn compute_module_path(file_path: Option<&Path>, module_root: Option<&Path>) -> Vec<String> {
    let (Some(fp), Some(root)) = (file_path, module_root) else {
        return Vec::new();
    };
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
            dialect: prev.map(|p| p.dialect.clone()).unwrap_or(DialectKind::Mock),
            catalog: prev.map(|p| p.catalog.clone()).unwrap_or_default(),
            schema_text: prev.and_then(|p| p.schema_text.clone()),
            load_error: Some(err),
        },
        Ok(loaded) => {
            let entry_path = Some(loaded.resolve(&loaded.config.entry));
            let schema_path = loaded.resolve(&loaded.config.schema);
            let schema_mtime = file_mtime(&schema_path);
            let is_json_schema = schema_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            let schema_text = if is_json_schema {
                None
            } else {
                fs::read_to_string(&schema_path).ok()
            };
            let backend_bin = loaded.resolve_backend();
            let dialect = match DialectKind::resolve(
                &loaded.config.dialect,
                backend_bin.as_deref(),
            ) {
                Ok(d) => d,
                Err(err) => {
                    return ProjectEntry {
                        config_path: config_path.to_path_buf(),
                        config_mtime,
                        entry_path,
                        schema_path: Some(schema_path),
                        schema_mtime,
                        dialect: prev.map(|p| p.dialect.clone()).unwrap_or(DialectKind::Mock),
                        catalog: prev.map(|p| p.catalog.clone()).unwrap_or_default(),
                        schema_text: schema_text
                            .or_else(|| prev.and_then(|p| p.schema_text.clone())),
                        load_error: Some(err),
                    };
                }
            };
            let catalog_res = if is_json_schema {
                load_catalog_from_json_file(&schema_path)
            } else {
                load_catalog_from_ddl_files(std::slice::from_ref(&schema_path), dialect.as_dialect())
            };
            match catalog_res {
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

fn collect_rpcql_files(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || matches!(name, "target" | "node_modules") {
            continue;
        }
        if path.is_dir() {
            collect_rpcql_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rpcql") {
            out.insert(path);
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

use crate::ast::*;
use crate::diag::Diagnostic;
use crate::{lexer, parser, token};
use rpcql_core::Span;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

/// Root-relative module path (`vec![]` represents the entry file).
pub type ModulePath = Vec<String>;

/// Loads `.rpcql` module sources by root-relative path segments (e.g. `["a", "b"]` -> `a/b.rpcql`).
pub trait ModuleLoader {
    /// Returns `None` if no module file exists at `path`, or `Some(Ok(source))` / `Some(Err(msg))`
    /// if the file exists.
    fn load_module(&self, path: &[String]) -> Option<Result<String, String>>;

    /// Returns `true` if a module file exists at `path`.
    fn module_exists(&self, path: &[String]) -> bool {
        self.load_module(path).is_some()
    }
}

/// Loader that never resolves any external modules (used by single-file `compile` / `analyze`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopModuleLoader;

impl ModuleLoader for NoopModuleLoader {
    fn load_module(&self, _path: &[String]) -> Option<Result<String, String>> {
        None
    }

    fn module_exists(&self, _path: &[String]) -> bool {
        false
    }
}

/// Loads modules from disk relative to `root_dir` (the directory containing the entry `.rpcql` file).
#[derive(Debug, Clone)]
pub struct FsModuleLoader {
    root_dir: PathBuf,
}

impl FsModuleLoader {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    pub fn root_dir(&self) -> &std::path::Path {
        &self.root_dir
    }

    pub fn resolve_path(&self, path: &[String]) -> Option<PathBuf> {
        if path.is_empty() {
            return None;
        }
        let mut p = self.root_dir.clone();
        for seg in &path[..path.len() - 1] {
            p.push(seg);
        }
        let last = path.last()?;
        p.push(format!("{last}.rpcql"));
        Some(p)
    }
}

impl ModuleLoader for FsModuleLoader {
    fn load_module(&self, path: &[String]) -> Option<Result<String, String>> {
        let file = self.resolve_path(path)?;
        if !file.is_file() {
            return None;
        }
        Some(
            std::fs::read_to_string(&file)
                .map_err(|e| format!("failed to read `{}`: {e}", file.display())),
        )
    }

    fn module_exists(&self, path: &[String]) -> bool {
        self.resolve_path(path).is_some_and(|p| p.is_file())
    }
}

/// In-memory module loader for tests and overlay adapters.
#[derive(Debug, Default, Clone)]
pub struct MemoryModuleLoader {
    files: HashMap<ModulePath, String>,
}

impl MemoryModuleLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_module(
        mut self,
        path: impl IntoIterator<Item = impl Into<String>>,
        source: impl Into<String>,
    ) -> Self {
        self.files
            .insert(path.into_iter().map(Into::into).collect(), source.into());
        self
    }

    pub fn insert(&mut self, path: ModulePath, source: String) {
        self.files.insert(path, source);
    }
}

impl ModuleLoader for MemoryModuleLoader {
    fn load_module(&self, path: &[String]) -> Option<Result<String, String>> {
        self.files.get(path).cloned().map(Ok)
    }

    fn module_exists(&self, path: &[String]) -> bool {
        self.files.contains_key(path)
    }
}

/// A parsed module along with its lex/parse diagnostics (already tagged with `path`).
#[derive(Debug, Clone)]
pub struct LoadedModule {
    pub path: ModulePath,
    pub source: String,
    pub tokens: Vec<token::Token>,
    pub comments: Vec<lexer::Comment>,
    pub program: Program,
    pub diagnostics: Vec<Diagnostic>,
}

/// A dependency graph of loaded `.rpcql` modules ordered leaves-first for typechecking.
#[derive(Debug, Clone)]
pub struct ModuleGraph {
    pub root: ModulePath,
    pub modules: BTreeMap<ModulePath, LoadedModule>,
    pub topo_order: Vec<ModulePath>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Loads the module graph starting from the entry file (`vec![]`) using `loader`.
pub fn load_graph(root_source: &str, loader: &dyn ModuleLoader) -> ModuleGraph {
    load_graph_for(Vec::new(), root_source, loader)
}

/// Loads the module graph starting from `root_path` (useful when analyzing a non-root file in LSP).
pub fn load_graph_for(
    root_path: ModulePath,
    root_source: &str,
    loader: &dyn ModuleLoader,
) -> ModuleGraph {
    load_graph_with_extras(root_path, root_source, Vec::new(), loader)
}

/// Loads the module graph plus any additional root files (e.g. `*_test.rpcql` files discovered by
/// `rpcql test`) and their transitive dependencies (including `suite` imports).
pub fn load_graph_with_extras(
    root_path: ModulePath,
    root_source: &str,
    extras: Vec<(ModulePath, String)>,
    loader: &dyn ModuleLoader,
) -> ModuleGraph {
    let mut ctx = GraphBuilder {
        root_path: root_path.clone(),
        loader,
        modules: BTreeMap::new(),
        state: HashMap::new(),
        stack: Vec::new(),
        root_edge_span: None,
        topo_order: Vec::new(),
        diagnostics: Vec::new(),
    };

    if loader.module_exists(&["schema".to_string()]) {
        ctx.diagnostics.push(
            Diagnostic::error(
                Span::default(),
                "module file `schema.rpcql` is reserved for the database catalog; rename or remove it",
            )
            .with_module(root_path.clone()),
        );
    }

    let root_mod = parse_module(root_path.clone(), root_source.to_string());
    ctx.diagnostics.extend(root_mod.diagnostics.clone());
    ctx.modules.insert(root_path.clone(), root_mod);
    let mut to_visit = vec![root_path.clone()];
    for (mpath, msrc) in extras {
        if !ctx.modules.contains_key(&mpath) {
            let parsed = parse_module(mpath.clone(), msrc);
            ctx.diagnostics.extend(parsed.diagnostics.clone());
            ctx.modules.insert(mpath.clone(), parsed);
            to_visit.push(mpath);
        }
    }
    for mpath in to_visit {
        if !ctx.state.contains_key(&mpath) {
            ctx.visit(&mpath);
        }
    }

    ModuleGraph {
        root: root_path,
        modules: ctx.modules,
        topo_order: ctx.topo_order,
        diagnostics: ctx.diagnostics,
    }
}

struct GraphBuilder<'a> {
    root_path: ModulePath,
    loader: &'a dyn ModuleLoader,
    modules: BTreeMap<ModulePath, LoadedModule>,
    /// 1 = visiting, 2 = done
    state: HashMap<ModulePath, u8>,
    stack: Vec<ModulePath>,
    root_edge_span: Option<Span>,
    topo_order: Vec<ModulePath>,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> GraphBuilder<'a> {
    fn exists(&self, path: &[String]) -> bool {
        if path.is_empty() {
            return false;
        }
        path == self.root_path.as_slice()
            || self.modules.contains_key(path)
            || self.loader.module_exists(path)
    }

    fn visit(&mut self, current: &ModulePath) {
        if matches!(self.state.get(current), Some(2)) {
            return;
        }
        self.state.insert(current.clone(), 1);
        self.stack.push(current.clone());

        let program = self.modules[current].program.clone();
        let deps = self.collect_deps(current, &program);

        for (dep, span) in deps {
            match self.state.get(&dep).copied() {
                Some(2) => continue,
                Some(1) => {
                    let start_idx = self.stack.iter().position(|p| p == &dep).unwrap_or(0);
                    let mut cycle: Vec<String> = self.stack[start_idx..]
                        .iter()
                        .map(|p| format_mod_path(p))
                        .collect();
                    cycle.push(format_mod_path(&dep));
                    let msg = format!("circular module import detected: {}", cycle.join(" -> "));
                    self.diagnostics.push(
                        Diagnostic::error(span, msg.clone()).with_module(current.clone()),
                    );
                    if current != &self.root_path
                        && dep == self.root_path
                        && let Some(rspan) = self.root_edge_span
                    {
                        self.diagnostics.push(
                            Diagnostic::error(rspan, msg).with_module(self.root_path.clone()),
                        );
                    }
                    continue;
                }
                _ => {}
            }

            if !self.modules.contains_key(&dep) {
                match self.loader.load_module(&dep) {
                    Some(Ok(src)) => {
                        let loaded = parse_module(dep.clone(), src);
                        self.diagnostics.extend(loaded.diagnostics.clone());
                        self.modules.insert(dep.clone(), loaded);
                    }
                    Some(Err(err)) => {
                        self.diagnostics.push(
                            Diagnostic::error(span, err).with_module(current.clone()),
                        );
                        continue;
                    }
                    None => {
                        let file_hint = format!("{}.rpcql", dep.join("/"));
                        self.diagnostics.push(
                            Diagnostic::error(
                                span,
                                format!(
                                    "cannot find module `{}` (expected `{file_hint}`)",
                                    dep.join("::")
                                ),
                            )
                            .with_module(current.clone()),
                        );
                        continue;
                    }
                }
            }

            let prev_root_edge = if current == &self.root_path {
                self.root_edge_span.replace(span)
            } else {
                None
            };
            self.visit(&dep);
            if current == &self.root_path {
                self.root_edge_span = prev_root_edge;
            }
        }

        self.stack.pop();
        self.state.insert(current.clone(), 2);
        self.topo_order.push(current.clone());
    }

    fn collect_deps(&mut self, current: &ModulePath, program: &Program) -> Vec<(ModulePath, Span)> {
        let mut deps: Vec<(ModulePath, Span)> = Vec::new();
        let mut seen: HashSet<ModulePath> = HashSet::new();
        let mut push_dep = |path: ModulePath, span: Span| {
            if seen.insert(path.clone()) {
                deps.push((path, span));
            }
        };

        let mut local_types: HashSet<&str> = HashSet::new();
        let mut imported_bindings: HashSet<&str> = HashSet::new();

        for item in &program.items {
            match item {
                Item::Struct(d) => {
                    local_types.insert(d.name.node.as_str());
                }
                Item::Enum(d) => {
                    local_types.insert(d.name.node.as_str());
                }
                Item::TypeAlias(d) => {
                    local_types.insert(d.name.node.as_str());
                }
                Item::Import(ImportDecl::ModuleOrSymbol { path, alias, .. }) => {
                    if let Some(a) = alias {
                        imported_bindings.insert(a.node.as_str());
                    } else {
                        imported_bindings.insert(path.last().node.as_str());
                    }
                }
                _ => {}
            }
        }

        // Top-level imports first.
        for item in &program.items {
            if let Item::Import(ImportDecl::ModuleOrSymbol { path, span, .. }) = item {
                let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
                if segs.first().map(|s| s.as_str()) == Some("schema") {
                    self.diagnostics.push(
                        Diagnostic::error(
                            *span,
                            "module name `schema` is reserved for the database catalog",
                        )
                        .with_module(current.clone()),
                    );
                    continue;
                }
                if self.exists(&segs) {
                    push_dep(segs, *span);
                } else if segs.len() >= 2 && self.exists(&segs[..segs.len() - 1]) {
                    push_dep(segs[..segs.len() - 1].to_vec(), *span);
                } else {
                    let mod_hint = format!("{}.rpcql", segs.join("/"));
                    let msg = if segs.len() >= 2 {
                        let parent_hint = format!("{}.rpcql", segs[..segs.len() - 1].join("/"));
                        format!(
                            "cannot find module `{}` (checked `{mod_hint}` and `{parent_hint}`)",
                            segs.join("::")
                        )
                    } else {
                        format!(
                            "cannot find module `{}` (expected `{mod_hint}`)",
                            segs.join("::")
                        )
                    };
                    self.diagnostics
                        .push(Diagnostic::error(*span, msg).with_module(current.clone()));
                }
            }
        }

        // Multi-segment inline paths (e.g. `a::b::Foo`) without explicit imports.
        let mut inline_paths: Vec<&TypePath> = Vec::new();
        collect_program_paths(program, &mut inline_paths);
        for path in inline_paths {
            if path.segments.len() < 2 {
                continue;
            }
            let first = path.segments[0].node.as_str();
            if first == "schema" || local_types.contains(first) {
                continue;
            }
            let min_k = if imported_bindings.contains(first) {
                // `first` already names an imported module/alias/symbol, so only
                // check deeper submodule prefixes (e.g. `a::b::f` after `import a;`).
                2
            } else {
                1
            };
            let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
            for k in (min_k..segs.len()).rev() {
                if self.exists(&segs[..k]) {
                    push_dep(segs[..k].to_vec(), path.span());
                    break;
                }
            }
        }

        deps
    }
}

fn parse_module(path: ModulePath, source: String) -> LoadedModule {
    let lex_out = lexer::lex_lossy(&source);
    let mut diagnostics: Vec<Diagnostic> = lex_out
        .errors
        .into_iter()
        .map(|d| d.with_module(path.clone()))
        .collect();
    let parse_out = parser::parse_lossy(lex_out.tokens.clone());
    diagnostics.extend(
        parse_out
            .errors
            .into_iter()
            .map(|d| d.with_module(path.clone())),
    );
    LoadedModule {
        path,
        source,
        tokens: lex_out.tokens,
        comments: lex_out.comments,
        program: parse_out.program,
        diagnostics,
    }
}

pub fn format_mod_path(path: &[String]) -> String {
    if path.is_empty() {
        "<entry>".to_string()
    } else {
        path.join("::")
    }
}

fn collect_program_paths<'a>(program: &'a Program, out: &mut Vec<&'a TypePath>) {
    for item in &program.items {
        match item {
            Item::Import(_) => {}
            Item::TypeAlias(ta) => collect_type_paths(&ta.ty, out),
            Item::Struct(sd) => {
                for f in &sd.fields {
                    collect_type_paths(&f.ty, out);
                }
            }
            Item::Enum(ed) => {
                for v in &ed.variants {
                    match &v.kind {
                        EnumVariantKind::Unit => {}
                        EnumVariantKind::Tuple(ts) => {
                            for t in ts {
                                collect_type_paths(t, out);
                            }
                        }
                        EnumVariantKind::Struct(fs) => {
                            for f in fs {
                                collect_type_paths(&f.ty, out);
                            }
                        }
                    }
                }
            }
            Item::Fn(d) => {
                for p in &d.params {
                    collect_pat_paths(&p.pattern, out);
                    collect_type_paths(&p.ty, out);
                }
                if let Some(rt) = &d.ret_type {
                    collect_type_paths(rt, out);
                }
                collect_block_paths(&d.body, out);
            }
            Item::Query(d) => {
                for p in &d.params {
                    collect_pat_paths(&p.pattern, out);
                    collect_type_paths(&p.ty, out);
                }
                if let Some(rt) = &d.ret_type {
                    collect_type_paths(rt, out);
                }
                collect_block_paths(&d.body, out);
            }
            Item::Modify(d) => {
                for p in &d.params {
                    collect_pat_paths(&p.pattern, out);
                    collect_type_paths(&p.ty, out);
                }
                if let Some(rt) = &d.ret_type {
                    collect_type_paths(rt, out);
                }
                collect_block_paths(&d.body, out);
            }
            Item::Suite(s) => {
                for item in &s.items {
                    match item {
                        SuiteItem::ImportDb { path, .. } => out.push(path),
                        SuiteItem::Db(db) => {
                            if let Some(p) = &db.parent {
                                out.push(p);
                            }
                            for tbl in &db.tables {
                                for row in &tbl.rows {
                                    for f in &row.node {
                                        if let Some(v) = &f.value {
                                            collect_expr_paths(v, out);
                                        }
                                    }
                                }
                            }
                        }
                        SuiteItem::Test(t) => {
                            for p in &t.params {
                                collect_pat_paths(&p.pattern, out);
                                collect_type_paths(&p.ty, out);
                            }
                            if let Some(u) = &t.using_db {
                                out.push(u);
                            }
                            collect_block_paths(&t.body, out);
                            if let Some(cases) = &t.cases {
                                for c in &cases.node {
                                    collect_expr_paths(&c.value, out);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn collect_type_paths<'a>(ty: &'a TypeExpr, out: &mut Vec<&'a TypePath>) {
    match &ty.kind {
        TypeExprKind::Named { path, args } => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
            for a in args {
                collect_type_paths(a, out);
            }
        }
        TypeExprKind::Typeof(e) | TypeExprKind::Rowof(e) => collect_expr_paths(e, out),
        TypeExprKind::Record(fs) => {
            for (_, t) in fs {
                collect_type_paths(t, out);
            }
        }
        TypeExprKind::RecordUpdate { base, clauses } => {
            collect_type_paths(base, out);
            for c in clauses {
                if let RecordTypeClause::Assign { ty, .. } = c {
                    collect_type_paths(ty, out);
                }
            }
        }
        TypeExprKind::Tuple(ts) => {
            for t in ts {
                collect_type_paths(t, out);
            }
        }
        TypeExprKind::Unit => {}
        TypeExprKind::Rel(t) | TypeExprKind::Mod(t) | TypeExprKind::Ptr(t) => {
            collect_type_paths(t, out);
        }
        TypeExprKind::Fn { params, ret } => {
            for p in params {
                collect_type_paths(p, out);
            }
            collect_type_paths(ret, out);
        }
        TypeExprKind::Callback { param, ret } => {
            collect_type_paths(param, out);
            collect_type_paths(ret, out);
        }
    }
}

fn collect_pat_paths<'a>(pat: &'a Pattern, out: &mut Vec<&'a TypePath>) {
    match &pat.kind {
        PatternKind::Wildcard | PatternKind::Binding(_) | PatternKind::Literal(_) => {}
        PatternKind::Tuple(ps) | PatternKind::Or(ps) => {
            for p in ps {
                collect_pat_paths(p, out);
            }
        }
        PatternKind::UnitVariant(path) => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
        }
        PatternKind::TupleVariant { path, elems } => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
            for p in elems {
                collect_pat_paths(p, out);
            }
        }
        PatternKind::StructOrVariant { path, fields, .. } => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
            for f in fields {
                if let Some(p) = &f.pattern {
                    collect_pat_paths(p, out);
                }
            }
        }
    }
}

fn collect_block_paths<'a>(block: &'a Block, out: &mut Vec<&'a TypePath>) {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Empty(_) | Stmt::Import(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Seed(seed) => {
                for row in &seed.rows {
                    for f in &row.node {
                        if let Some(v) = &f.value {
                            collect_expr_paths(v, out);
                        }
                    }
                }
            }
            Stmt::Let {
                pattern, ty, value, ..
            } => {
                collect_pat_paths(pattern, out);
                if let Some(t) = ty {
                    collect_type_paths(t, out);
                }
                collect_expr_paths(value, out);
            }
            Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                ..
            } => {
                collect_pat_paths(pattern, out);
                if let Some(t) = ty {
                    collect_type_paths(t, out);
                }
                collect_expr_paths(value, out);
                collect_block_paths(else_block, out);
            }
            Stmt::Assign { value, .. } => collect_expr_paths(value, out),
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_expr_paths(v, out);
                }
            }
            Stmt::Expr { expr, .. } => collect_expr_paths(expr, out),
        }
    }
    if let Some(tail) = &block.tail {
        collect_expr_paths(tail, out);
    }
}

fn collect_expr_paths<'a>(expr: &'a Expr, out: &mut Vec<&'a TypePath>) {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::ModNoop => {}
        ExprKind::Path(path) => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
        }
        ExprKind::RecordLit(fields) => {
            for f in fields {
                if let Some(v) = &f.value {
                    collect_expr_paths(v, out);
                }
            }
        }
        ExprKind::StructLit { path, fields } => {
            if path.segments.len() >= 2 {
                out.push(path);
            }
            for f in fields {
                if let Some(v) = &f.value {
                    collect_expr_paths(v, out);
                }
            }
        }
        ExprKind::ListLit(es) | ExprKind::TupleLit(es) => {
            for e in es {
                collect_expr_paths(e, out);
            }
        }
        ExprKind::Ascribe { expr, ty } => {
            collect_expr_paths(expr, out);
            collect_type_paths(ty, out);
        }
        ExprKind::FieldAccess { base, .. } | ExprKind::TupleAccess { base, .. } => {
            collect_expr_paths(base, out);
        }
        ExprKind::Call { callee, args } => {
            collect_expr_paths(callee, out);
            for a in args {
                collect_expr_paths(a, out);
            }
        }
        ExprKind::RelOp { base, op } => {
            collect_expr_paths(base, out);
            match op {
                RelOpCall::GroupBy { proj, .. }
                | RelOpCall::Aggregate { proj, .. }
                | RelOpCall::Window { proj, .. } => {
                    collect_qcb_paths(proj, out);
                }
                RelOpCall::Sort { .. } => {}
                RelOpCall::Insert { source, .. } => match source {
                    InsertSource::Record { items, .. } => {
                        for it in items {
                            if let RecordLitItem::Assign { value, .. } = it {
                                collect_qexpr_paths(value, out);
                            }
                        }
                    }
                    InsertSource::Expr(e) => collect_expr_paths(e, out),
                },
                RelOpCall::OnConflict { updater, .. } => {
                    if let Some(u) = updater {
                        collect_expr_paths(u, out);
                    }
                }
                RelOpCall::Named { args, .. } => {
                    for a in args {
                        collect_expr_paths(a, out);
                    }
                }
            }
        }
        ExprKind::Unary { expr, .. } | ExprKind::AddrOf(expr) | ExprKind::Deref(expr) => {
            collect_expr_paths(expr, out);
        }
        ExprKind::Binary { left, right, .. } => {
            collect_expr_paths(left, out);
            collect_expr_paths(right, out);
        }
        ExprKind::ScriptLambda {
            params,
            ret_type,
            body,
        } => {
            for p in params {
                collect_pat_paths(&p.pattern, out);
                if let Some(t) = &p.ty {
                    collect_type_paths(t, out);
                }
            }
            if let Some(rt) = ret_type {
                collect_type_paths(rt, out);
            }
            collect_expr_paths(body, out);
        }
        ExprKind::QueryCallback(cb) => collect_qcb_paths(cb, out),
        ExprKind::Block(b) => collect_block_paths(b, out),
        ExprKind::If {
            cond,
            then_block,
            else_expr,
        } => {
            collect_expr_paths(cond, out);
            collect_block_paths(then_block, out);
            if let Some(e) = else_expr {
                collect_expr_paths(e, out);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_expr,
        } => {
            collect_pat_paths(pattern, out);
            collect_expr_paths(value, out);
            collect_block_paths(then_block, out);
            if let Some(e) = else_expr {
                collect_expr_paths(e, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_expr_paths(scrutinee, out);
            for arm in arms {
                collect_pat_paths(&arm.pattern, out);
                if let Some(g) = &arm.guard {
                    collect_expr_paths(g, out);
                }
                collect_expr_paths(&arm.body, out);
            }
        }
        ExprKind::While { cond, body } => {
            collect_expr_paths(cond, out);
            collect_block_paths(body, out);
        }
        ExprKind::For {
            pattern,
            iter,
            body,
        } => {
            collect_pat_paths(pattern, out);
            collect_expr_paths(iter, out);
            collect_block_paths(body, out);
        }
    }
}

fn collect_qcb_paths<'a>(cb: &'a QueryCallback, out: &mut Vec<&'a TypePath>) {
    collect_pat_paths(&cb.pattern, out);
    if let Some(t) = &cb.ty {
        collect_type_paths(t, out);
    }
    collect_qexpr_paths(&cb.body, out);
}

fn collect_qexpr_paths<'a>(qe: &'a QExpr, out: &mut Vec<&'a TypePath>) {
    match &qe.kind {
        QExprKind::Literal(_) | QExprKind::Ident(_) => {}
        QExprKind::Call { args, .. } => {
            for a in args {
                collect_qexpr_paths(a, out);
            }
        }
        QExprKind::RecordLit(items) => {
            for it in items {
                if let RecordLitItem::Assign { value, .. } = it {
                    collect_qexpr_paths(value, out);
                }
            }
        }
        QExprKind::RecordUpdate { base, clauses } => {
            collect_qexpr_paths(base, out);
            for c in clauses {
                if let RecordUpdateClause::Assign { value, .. } = c {
                    collect_qexpr_paths(value, out);
                }
            }
        }
        QExprKind::FieldAccess { base, .. } | QExprKind::TupleAccess { base, .. } => {
            collect_qexpr_paths(base, out);
        }
        QExprKind::Ascribe { expr, ty } => {
            collect_qexpr_paths(expr, out);
            collect_type_paths(ty, out);
        }
        QExprKind::Unary { expr, .. } | QExprKind::Deref(expr) => collect_qexpr_paths(expr, out),
        QExprKind::Binary { left, right, .. } => {
            collect_qexpr_paths(left, out);
            collect_qexpr_paths(right, out);
        }
        QExprKind::In { expr, rhs } => {
            collect_qexpr_paths(expr, out);
            if let QInRhs::List(es) = rhs {
                for e in es {
                    collect_qexpr_paths(e, out);
                }
            }
        }
        QExprKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            collect_qexpr_paths(cond, out);
            collect_qexpr_paths(then_expr, out);
            collect_qexpr_paths(else_expr, out);
        }
    }
}

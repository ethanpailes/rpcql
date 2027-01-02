use crate::ast::{self, Ident, Pattern, PatternKind, QExpr, QExprKind, QInRhs, QPathStep};
use crate::diag::{CompileResult, Diagnostic};
use crate::exhaust::is_exhaustive;
use crate::infer::{InfType, TypeCtx};
use crate::loader::{format_mod_path, ModuleGraph, ModulePath};
use crate::semantics::{SemanticIndex, Symbol, SymbolKind};
use rpcql_core::{
    qualify_name, AggKind, BinOp, BlockIr, BuiltinFn, CaptureIr, CaptureKind, Catalog,
    CompiledModule, Dialect, EnumDef, EnumId, EnumVariantDef, EnumVariantInitIr, EnumVariantKind,
    EnumVariantPatternIr, ExprIr, ExprIrKind, FnId, InsertSourceIr, JoinKind, LValueIr, Literal,
    LocalDef, LocalId, MatchArmIr, ModId, PathStep, PatternIr, QueryCallbackIr, QueryId,
    QueryParamIr, RelOpIr, RowId, RowLock, RowLockMode, RowLockWait, ScalarIr, ScalarIrKind,
    ScalarType, ScriptFn, ScriptMod,
    ScriptQuery, SetOpKind, SortKeyIr, Span, StmtIr, StructDef, StructFieldDef, StructId, Type,
    UnOp, FORMAT_VERSION,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const VAR_PREFIX: &str = "\0var:";

/// Output of [`check_and_analyze`], always including the collected [`SemanticIndex`] and any
/// diagnostics, and `Some(CompiledModule)` when checking and schema analysis succeed cleanly.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckOutput {
    pub module: Option<CompiledModule>,
    pub semantics: SemanticIndex,
    pub errors: Vec<Diagnostic>,
}

pub fn check_and_lower<D: Dialect>(
    program: &ast::Program,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<CompiledModule> {
    let graph = single_module_graph(program.clone());
    check_graph_and_lower(&graph, catalog, dialect)
}

/// Typechecks and lowers a pre-loaded multi-file [`ModuleGraph`] into one linked [`CompiledModule`].
pub fn check_graph_and_lower<D: Dialect + ?Sized>(
    graph: &ModuleGraph,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<CompiledModule> {
    let mut checker = Checker::new(catalog, dialect, None);
    let (mut module, entry_spans) = checker.run_graph(graph);
    if !checker.errors.is_empty() {
        return Err(checker.errors);
    }
    let span_refs: HashMap<&str, Span> = entry_spans
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    module.referenced_schema = crate::analysis::analyze_module(&module, catalog, &span_refs)?;
    Ok(module)
}

/// Typechecks and lowers a pre-loaded multi-file [`ModuleGraph`] plus all `suite` blocks into a
/// standalone [`rpcql_core::CompiledTestPlan`].
pub fn check_graph_for_tests<D: Dialect + ?Sized>(
    graph: &ModuleGraph,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<rpcql_core::CompiledTestPlan> {
    let mut checker = Checker::new(catalog, dialect, None);
    checker.save_module_snapshots = true;
    let (base_module, entry_spans) = checker.run_graph(graph);
    if !checker.errors.is_empty() {
        return Err(checker.errors);
    }
    let mut all_queries = Vec::new();
    let mut all_mods = Vec::new();
    let mut all_entry_spans: HashMap<String, Span> = entry_spans;
    for mod_path in &graph.topo_order {
        if let Some(exports) = checker.module_exports.get(mod_path) {
            for mut q in exports.queries.clone() {
                let qname = qualify_name(mod_path, &q.name, "::");
                let span = exports.query_spans.get(&q.name).copied().unwrap_or_default();
                q.id = QueryId(all_queries.len() as u32);
                q.module = mod_path.clone();
                q.name = qname.clone();
                all_entry_spans.entry(qname).or_insert(span);
                all_queries.push(q);
            }
            for mut m in exports.modifications.clone() {
                let mname = qualify_name(mod_path, &m.name, "::");
                let span = exports.mod_spans.get(&m.name).copied().unwrap_or_default();
                m.id = ModId(all_mods.len() as u32);
                m.module = mod_path.clone();
                m.name = mname.clone();
                all_entry_spans.entry(mname).or_insert(span);
                all_mods.push(m);
            }
        }
    }
    let mut test_module = CompiledModule {
        queries: all_queries,
        modifications: all_mods,
        ..base_module
    };
    let span_refs: HashMap<&str, Span> = all_entry_spans
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    test_module.referenced_schema = crate::analysis::analyze_module(&test_module, catalog, &span_refs)?;
    let (dbs, suites) = checker.check_all_suites(graph);
    if !checker.errors.is_empty() {
        return Err(checker.errors);
    }
    Ok(rpcql_core::CompiledTestPlan {
        module: test_module,
        dbs,
        suites,
    })
}

/// Typechecks `program` while collecting an editor-oriented [`SemanticIndex`].
/// Partial semantic information is preserved even when `errors` is non-empty.
pub fn check_and_analyze<D: Dialect>(
    program: &ast::Program,
    catalog: &Catalog,
    dialect: &D,
) -> CheckOutput {
    let graph = single_module_graph(program.clone());
    check_graph_and_analyze(&graph, catalog, dialect)
}

/// Typechecks a [`ModuleGraph`] while collecting a [`SemanticIndex`] for `graph.root`.
pub fn check_graph_and_analyze<D: Dialect + ?Sized>(
    graph: &ModuleGraph,
    catalog: &Catalog,
    dialect: &D,
) -> CheckOutput {
    let mut checker = Checker::new(catalog, dialect, Some(graph.root.clone()));
    checker.save_module_snapshots = true;
    let (mut module, entry_spans) = checker.run_graph(graph);
    let root_mod = mod_opt(&graph.root);
    let root_has_errors = checker.errors.iter().any(|d| d.module == root_mod);
    let has_any_suites = graph
        .modules
        .get(&graph.root)
        .is_some_and(|m| m.program.items.iter().any(|i| matches!(i, ast::Item::Suite(_))));
    if has_any_suites {
        let _ = checker.check_all_suites(graph);
    }
    let semantics = checker.saved_semantics.take().unwrap_or_default();
    let mut errors = checker.errors;
    if root_has_errors {
        return CheckOutput {
            module: None,
            semantics,
            errors,
        };
    }
    let span_refs: HashMap<&str, Span> = entry_spans
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    match crate::analysis::analyze_module(&module, catalog, &span_refs) {
        Ok(ref_schema) => {
            module.referenced_schema = ref_schema;
            let out_mod = errors.is_empty().then_some(module);
            CheckOutput {
                module: out_mod,
                semantics,
                errors,
            }
        }
        Err(analysis_errs) => {
            for mut d in analysis_errs {
                if !graph.root.is_empty() && d.module.is_none() {
                    d = d.with_module(graph.root.clone());
                }
                errors.push(d);
            }
            CheckOutput {
                module: None,
                semantics,
                errors,
            }
        }
    }
}

fn single_module_graph(program: ast::Program) -> ModuleGraph {
    let mut modules = BTreeMap::new();
    modules.insert(
        Vec::new(),
        crate::loader::LoadedModule {
            path: Vec::new(),
            source: String::new(),
            tokens: Vec::new(),
            comments: Vec::new(),
            program,
            diagnostics: Vec::new(),
        },
    );
    ModuleGraph {
        root: Vec::new(),
        modules,
        topo_order: vec![Vec::new()],
        diagnostics: Vec::new(),
    }
}

fn mod_opt(path: &[String]) -> Option<Vec<String>> {
    if path.is_empty() {
        None
    } else {
        Some(path.to_vec())
    }
}

#[derive(Clone, Copy)]
enum TypeEntry {
    Struct(StructId),
    Enum(EnumId),
    Alias(usize),         // index into current module's type_aliases
    ResolvedAlias(usize), // index into global resolved_aliases (from another module)
}

#[derive(Clone)]
struct ResolvedAlias {
    module: ModulePath,
    name: String,
    type_params: Vec<String>,
    body: InfType,
    span: Span,
    doc: Option<String>,
}

#[derive(Default, Clone)]
struct ModuleScopeSnapshot {
    type_ns: HashMap<String, TypeEntry>,
    type_aliases: Vec<ast::TypeAliasDecl>,
    root_scope: Scope,
    fns: HashMap<String, FnSigInfo>,
    imported_modules: HashMap<String, ModulePath>,
    imported_entries: Vec<(ModulePath, String, Option<String>, Span)>,
}

#[derive(Default, Clone)]
struct ModuleExports {
    types: HashMap<String, TypeEntry>,
    fns: HashMap<String, FnSigInfo>,
    queries: Vec<ScriptQuery>,
    query_spans: HashMap<String, Span>,
    modifications: Vec<ScriptMod>,
    mod_spans: HashMap<String, Span>,
}

#[derive(Clone)]
enum ValueEntry {
    Local {
        id: LocalId,
        ty: InfType,
    },
    Table(String),
}

#[derive(Default, Clone)]
struct Scope {
    values: HashMap<String, ValueEntry>,
    explicit_tables: HashSet<String>,
    /// Marks the boundary of a `fn` / `query` / `script_lambda` for capture tracking.
    is_fn_boundary: bool,
}

enum PendingOp {
    Un {
        op: UnOp,
        operand: InfType,
        ret: Option<InfType>,
        span: Span,
    },
    Bin {
        op: BinOp,
        left: InfType,
        right: InfType,
        ret: Option<InfType>,
        in_qexpr: bool,
        span: Span,
    },
    In {
        lhs: InfType,
        elem: InfType,
        ret: InfType,
        span: Span,
    },
    Cast {
        src: InfType,
        target: ScalarType,
        ret: InfType,
        span: Span,
    },
    HostCall {
        args: Vec<(InfType, Span)>,
        params: Vec<InfType>,
        ret_base: InfType,
        ret: InfType,
        span: Span,
    },
}

#[derive(Clone)]
struct FnSigInfo {
    id: FnId,
    /// Canonical declaration name (preserved across aliased imports `import m::f as g`).
    name: String,
    type_params: Vec<String>,
    param_ty: InfType,
    ret_ty: InfType,
}

#[derive(Clone)]
struct QuerySigInfo {
    id: QueryId,
    type_params: Vec<String>,
    named_params: Vec<(String, InfType)>,
    param_ty: InfType,
    ret_ty: InfType,
}

#[derive(Clone)]
struct ModSigInfo {
    id: ModId,
    type_params: Vec<String>,
    named_params: Vec<(String, InfType)>,
    param_ty: InfType,
    ret_ty: InfType,
}

#[derive(Clone)]
enum AggCtx {
    /// Inside `group_by` / `aggregate` projection, outside any aggregate call.
    GroupLevel { keys: BTreeSet<String> },
    /// Inside `window` projection, outside any aggregate or window call.
    WindowLevel { has_sort: bool, has_frame: bool },
    /// Inside an aggregate or window call argument (nesting forbidden).
    RowLevel,
}

struct QueryCtx {
    rows: HashMap<String, (RowId, InfType)>,
    row_owners: HashMap<RowId, String>,
    captures: Vec<CaptureIr>,
    agg_ctx: Option<AggCtx>,
}

struct Checker<'a, D: Dialect + ?Sized> {
    catalog: &'a Catalog,
    dialect: &'a D,
    tctx: TypeCtx,
    errors: Vec<Diagnostic>,

    current_module: ModulePath,
    collect_semantics_for: Option<ModulePath>,
    saved_semantics: Option<SemanticIndex>,
    save_module_snapshots: bool,
    module_snapshots: HashMap<ModulePath, ModuleScopeSnapshot>,
    in_test: bool,
    module_exports: HashMap<ModulePath, ModuleExports>,
    resolved_aliases: Vec<ResolvedAlias>,
    all_functions: Vec<ScriptFn>,
    next_fn_id: u32,
    next_query_id: u32,
    next_mod_id: u32,
    imported_modules: HashMap<String, ModulePath>,
    /// `(source_module, symbol_name, alias, import_span)` for imported `query`/`modify` items.
    imported_entries: Vec<(ModulePath, String, Option<String>, Span)>,
    /// `(source_module, alias, import_span)` for imported modules (`import a::b [as c];`).
    imported_mod_decls: Vec<(ModulePath, Option<String>, Span)>,

    type_ns: HashMap<String, TypeEntry>,
    type_aliases: Vec<ast::TypeAliasDecl>,
    resolving_aliases: HashSet<String>,

    structs: HashMap<StructId, StructDef>,
    struct_arities: HashMap<StructId, usize>,
    struct_order: Vec<StructId>,
    enums: HashMap<EnumId, EnumDef>,
    enum_arities: HashMap<EnumId, usize>,
    enum_order: Vec<EnumId>,
    pending_struct_decls: HashMap<StructId, ast::StructDecl>,
    pending_enum_decls: HashMap<EnumId, ast::EnumDecl>,
    pending_fn_decls: HashMap<String, (FnId, ast::FnDecl)>,
    resolving_structs: HashSet<StructId>,
    resolving_enums: HashSet<EnumId>,
    resolving_fns: HashSet<String>,
    pending_fn_bodies: HashMap<FnId, ast::FnDecl>,
    checked_fns: HashMap<FnId, (ScriptFn, InfType)>,
    checking_fns: HashSet<FnId>,
    own_fns: HashMap<String, FnSigInfo>,

    fns: HashMap<String, FnSigInfo>,
    fn_decls: Vec<(FnId, ast::FnDecl)>,
    queries: HashMap<String, QuerySigInfo>,
    query_decls: Vec<(QueryId, ast::QueryDecl)>,
    modifications: HashMap<String, ModSigInfo>,
    modify_decls: Vec<(ModId, ast::ModifyDecl)>,
    local_mod_rows: HashMap<LocalId, InfType>,
    local_tables: HashMap<LocalId, String>,
    in_query: bool,
    current_query_uses_lock: bool,
    locked_locals: HashSet<LocalId>,
    unlockable_locals: HashMap<LocalId, &'static str>,
    pending_row_owners: Vec<Option<String>>,

    scopes: Vec<Scope>,
    current_type_params: HashMap<String, u32>,
    current_locals: Vec<LocalDef>,
    current_local_types: HashMap<LocalId, InfType>,
    current_ret_ty: Option<InfType>,
    loop_depth: usize,
    next_row_id: u32,
    var_spans: HashMap<u32, Span>,
    fn_captures: Vec<Vec<LocalId>>,
    /// Deferred tuple-element projections and record field accesses on unresolved `InfType::Var`s.
    pending_tuple_checks: Vec<(InfType, usize, Span, InfType)>,
    pending_field_checks: Vec<(InfType, Ident, InfType)>,
    deferred_field_vars: HashSet<u32>,
    pending_op_checks: Vec<PendingOp>,
    pending_eq_checks: Vec<(BinOp, InfType, bool, Span)>,
    pending_bool3_checks: Vec<(InfType, Span, String)>,
    pending_capture_checks: Vec<(InfType, Span)>,
    pending_mod_noop_checks: Vec<(InfType, Span)>,
    resolving_pending_ops: bool,
    resolving_pending_eqs: bool,

    /// Optional semantic side-table (populated only while checking `collect_semantics_for`).
    semantics: Option<SemanticIndex>,
    struct_spans: HashMap<StructId, Span>,
    struct_modules: HashMap<StructId, ModulePath>,
    enum_spans: HashMap<EnumId, Span>,
    enum_modules: HashMap<EnumId, ModulePath>,
    fn_spans: HashMap<FnId, (Span, Option<String>)>,
    fn_modules: HashMap<FnId, ModulePath>,
    local_spans: HashMap<LocalId, Span>,
    row_spans: HashMap<RowId, Span>,
    struct_field_spans: HashMap<(StructId, String), Span>,
    enum_variant_spans: HashMap<(EnumId, String), Span>,
    enum_variant_field_spans: HashMap<(EnumId, String, String), Span>,
    type_param_spans: HashMap<String, Span>,
}

impl<'a, D: Dialect + ?Sized> Checker<'a, D> {
    fn new(catalog: &'a Catalog, dialect: &'a D, collect_semantics_for: Option<ModulePath>) -> Self {
        Self {
            catalog,
            dialect,
            tctx: TypeCtx::default(),
            errors: Vec::new(),
            current_module: Vec::new(),
            collect_semantics_for,
            saved_semantics: None,
            save_module_snapshots: false,
            module_snapshots: HashMap::new(),
            in_test: false,
            module_exports: HashMap::new(),
            resolved_aliases: Vec::new(),
            all_functions: Vec::new(),
            next_fn_id: 0,
            next_query_id: 0,
            next_mod_id: 0,
            imported_modules: HashMap::new(),
            imported_entries: Vec::new(),
            imported_mod_decls: Vec::new(),
            type_ns: HashMap::new(),
            type_aliases: Vec::new(),
            resolving_aliases: HashSet::new(),
            structs: HashMap::new(),
            struct_arities: HashMap::new(),
            struct_order: Vec::new(),
            enums: HashMap::new(),
            enum_arities: HashMap::new(),
            enum_order: Vec::new(),
            pending_struct_decls: HashMap::new(),
            pending_enum_decls: HashMap::new(),
            pending_fn_decls: HashMap::new(),
            resolving_structs: HashSet::new(),
            resolving_enums: HashSet::new(),
            resolving_fns: HashSet::new(),
            pending_fn_bodies: HashMap::new(),
            checked_fns: HashMap::new(),
            checking_fns: HashSet::new(),
            own_fns: HashMap::new(),
            fns: HashMap::new(),
            fn_decls: Vec::new(),
            queries: HashMap::new(),
            query_decls: Vec::new(),
            modifications: HashMap::new(),
            modify_decls: Vec::new(),
            local_mod_rows: HashMap::new(),
            local_tables: HashMap::new(),
            in_query: false,
            current_query_uses_lock: false,
            locked_locals: HashSet::new(),
            unlockable_locals: HashMap::new(),
            pending_row_owners: Vec::new(),
            scopes: vec![Scope::default()],
            current_type_params: HashMap::new(),
            current_locals: Vec::new(),
            current_local_types: HashMap::new(),
            current_ret_ty: None,
            loop_depth: 0,
            next_row_id: 0,
            var_spans: HashMap::new(),
            fn_captures: Vec::new(),
            pending_tuple_checks: Vec::new(),
            pending_field_checks: Vec::new(),
            deferred_field_vars: HashSet::new(),
            pending_op_checks: Vec::new(),
            pending_eq_checks: Vec::new(),
            pending_bool3_checks: Vec::new(),
            pending_capture_checks: Vec::new(),
            pending_mod_noop_checks: Vec::new(),
            resolving_pending_ops: false,
            resolving_pending_eqs: false,
            semantics: None,
            struct_spans: HashMap::new(),
            struct_modules: HashMap::new(),
            enum_spans: HashMap::new(),
            enum_modules: HashMap::new(),
            fn_spans: HashMap::new(),
            fn_modules: HashMap::new(),
            local_spans: HashMap::new(),
            row_spans: HashMap::new(),
            struct_field_spans: HashMap::new(),
            enum_variant_spans: HashMap::new(),
            enum_variant_field_spans: HashMap::new(),
            type_param_spans: HashMap::new(),
        }
    }

    fn record_module_ref(&mut self, span: Span, mod_path: &[String]) {
        if let Some(sem) = &mut self.semantics {
            sem.record_resolution(
                span,
                Symbol {
                    name: mod_path.join("::"),
                    kind: SymbolKind::Module,
                    def_span: Some(Span::new(0, 0)),
                    owner: None,
                    doc: None,
                    module: mod_opt(mod_path),
                },
            );
        }
    }

    fn resolve_type_path(&mut self, path: &ast::TypePath) -> Option<TypeEntry> {
        if let Some(ident) = path.as_single() {
            return self.type_ns.get(&ident.node).copied();
        }
        let first = &path.segments[0];
        if let Some(mod_path) = self.imported_modules.get(&first.node).cloned() {
            if path.segments.len() == 2 {
                self.record_module_ref(first.span, &mod_path);
                return self
                    .module_exports
                    .get(&mod_path)
                    .and_then(|e| e.types.get(&path.segments[1].node).copied());
            }
        }
        let mod_segs: Vec<String> = path.segments[..path.segments.len() - 1]
            .iter()
            .map(|s| s.node.clone())
            .collect();
        if let Some(exports) = self.module_exports.get(&mod_segs) {
            let entry = exports.types.get(&path.last().node).copied();
            if entry.is_some() {
                let prefix_span = path.segments[0]
                    .span
                    .merge(path.segments[path.segments.len() - 2].span);
                self.record_module_ref(prefix_span, &mod_segs);
            }
            entry
        } else {
            None
        }
    }

    fn expand_type_entry_to_struct(&mut self, entry: TypeEntry) -> Option<StructId> {
        match entry {
            TypeEntry::Struct(sid) => Some(sid),
            TypeEntry::Alias(idx) => {
                let ta = self.type_aliases.get(idx)?.clone();
                if !self.resolving_aliases.insert(ta.name.node.clone()) {
                    return None;
                }
                let saved_tp = std::mem::take(&mut self.current_type_params);
                for (i, p) in ta.type_params.iter().enumerate() {
                    self.current_type_params.insert(p.node.clone(), i as u32);
                }
                let body = self.resolve_type_expr(&ta.ty);
                self.current_type_params = saved_tp;
                self.resolving_aliases.remove(&ta.name.node);
                match self.tctx.resolve(&body) {
                    InfType::Struct { id, .. } => Some(id),
                    _ => None,
                }
            }
            TypeEntry::ResolvedAlias(idx) => {
                let body = self.resolved_aliases.get(idx)?.body.clone();
                match self.tctx.resolve(&body) {
                    InfType::Struct { id, .. } => Some(id),
                    _ => None,
                }
            }
            TypeEntry::Enum(_) => None,
        }
    }

    fn expand_type_entry_to_enum(&mut self, entry: TypeEntry) -> Option<EnumId> {
        match entry {
            TypeEntry::Enum(eid) => Some(eid),
            TypeEntry::Alias(idx) => {
                let ta = self.type_aliases.get(idx)?.clone();
                if !self.resolving_aliases.insert(ta.name.node.clone()) {
                    return None;
                }
                let saved_tp = std::mem::take(&mut self.current_type_params);
                for (i, p) in ta.type_params.iter().enumerate() {
                    self.current_type_params.insert(p.node.clone(), i as u32);
                }
                let body = self.resolve_type_expr(&ta.ty);
                self.current_type_params = saved_tp;
                self.resolving_aliases.remove(&ta.name.node);
                match self.tctx.resolve(&body) {
                    InfType::Enum { id, .. } => Some(id),
                    _ => None,
                }
            }
            TypeEntry::ResolvedAlias(idx) => {
                let body = self.resolved_aliases.get(idx)?.body.clone();
                match self.tctx.resolve(&body) {
                    InfType::Enum { id, .. } => Some(id),
                    _ => None,
                }
            }
            TypeEntry::Struct(_) => None,
        }
    }

    fn resolve_enum_prefix(&mut self, prefix: &[Ident]) -> Option<(EnumId, Span)> {
        if prefix.is_empty() {
            return None;
        }
        let tp = ast::TypePath {
            segments: prefix.to_vec(),
        };
        let last_span = prefix.last().unwrap().span;
        let entry = self.resolve_type_path(&tp)?;
        self.expand_type_entry_to_enum(entry)
            .map(|eid| (eid, last_span))
    }

    fn resolve_fn_path(&mut self, path: &ast::TypePath) -> Option<FnSigInfo> {
        if path.is_single() {
            let name = path.first().node.clone();
            if let Some(sig) = self.fns.get(&name).cloned() {
                return Some(sig);
            }
            self.ensure_fn_sig(&name);
            return self.fns.get(&name).cloned();
        }
        let first = &path.segments[0];
        if let Some(mod_path) = self.imported_modules.get(&first.node).cloned() {
            if path.segments.len() == 2 {
                let sig = self
                    .module_exports
                    .get(&mod_path)
                    .and_then(|e| e.fns.get(&path.segments[1].node).cloned());
                if sig.is_some() {
                    self.record_module_ref(first.span, &mod_path);
                }
                return sig;
            }
        }
        let mod_segs: Vec<String> = path.segments[..path.segments.len() - 1]
            .iter()
            .map(|s| s.node.clone())
            .collect();
        if let Some(exports) = self.module_exports.get(&mod_segs) {
            let sig = exports.fns.get(&path.last().node).cloned();
            if sig.is_some() {
                let prefix_span = path.segments[0]
                    .span
                    .merge(path.segments[path.segments.len() - 2].span);
                self.record_module_ref(prefix_span, &mod_segs);
            }
            sig
        } else {
            None
        }
    }

    fn record_enum_variant_ref(
        &mut self,
        eid: EnumId,
        def: &EnumDef,
        var: &EnumVariantDef,
        base_span: Span,
        member_span: Span,
    ) {
        if let Some(sem) = &mut self.semantics {
            let emod = self.enum_modules.get(&eid).and_then(|m| mod_opt(m));
            sem.record_resolution(
                base_span,
                Symbol {
                    name: def.name.clone(),
                    kind: SymbolKind::Enum,
                    def_span: self.enum_spans.get(&eid).copied(),
                    owner: None,
                    doc: def.doc.clone(),
                    module: emod.clone(),
                },
            );
            sem.record_resolution(
                member_span,
                Symbol {
                    name: var.name.clone(),
                    kind: SymbolKind::EnumVariant,
                    def_span: self
                        .enum_variant_spans
                        .get(&(eid, var.name.clone()))
                        .copied(),
                    owner: Some(def.name.clone()),
                    doc: var.doc.clone(),
                    module: emod,
                },
            );
        }
    }

    fn record_enum_variant_field_refs<'b>(
        &mut self,
        eid: EnumId,
        enum_name: &str,
        var_name: &str,
        vfields: &[StructFieldDef],
        names: impl Iterator<Item = &'b Ident>,
    ) {
        let Some(sem) = &mut self.semantics else {
            return;
        };
        let emod = self.enum_modules.get(&eid).and_then(|m| mod_opt(m));
        let owner = format!("{enum_name}::{var_name}");
        for ident in names {
            if let Some(sf) = vfields.iter().find(|f| f.name == ident.node) {
                sem.record_resolution(
                    ident.span,
                    Symbol {
                        name: sf.name.clone(),
                        kind: SymbolKind::StructField,
                        def_span: self
                            .enum_variant_field_spans
                            .get(&(eid, var_name.to_string(), sf.name.clone()))
                            .copied(),
                        owner: Some(owner.clone()),
                        doc: sf.doc.clone(),
                        module: emod.clone(),
                    },
                );
            }
        }
    }

    fn error(&mut self, span: Span, msg: impl Into<String>) {
        self.errors
            .push(Diagnostic::error(span, msg).with_module(self.current_module.clone()));
    }

    fn fresh_row_id(&mut self) -> RowId {
        let id = RowId(self.next_row_id);
        self.next_row_id += 1;
        id
    }

    fn alloc_local(&mut self, name: String, ty: InfType, mutable: bool, span: Span) -> LocalId {
        let id = LocalId(self.current_locals.len() as u32);
        let placeholder = self.encode_type(&ty, span);
        if let Some(sem) = &mut self.semantics {
            let cur_mod = mod_opt(&self.current_module);
            self.local_spans.insert(id, span);
            sem.record_expr_type(span, ty.clone());
            sem.record_definition(
                span,
                Symbol {
                    name: name.clone(),
                    kind: SymbolKind::Local,
                    def_span: Some(span),
                    owner: None,
                    doc: None,
                    module: cur_mod,
                },
            );
        }
        self.current_locals.push(LocalDef {
            id,
            name,
            ty: placeholder,
            mutable,
            escaped: false,
        });
        self.current_local_types.insert(id, ty);
        id
    }

    fn push_scope(&mut self, is_fn_boundary: bool) {
        self.scopes.push(Scope {
            is_fn_boundary,
            ..Scope::default()
        });
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn encode_type(&mut self, ty: &InfType, span: Span) -> Type {
        let r = self.tctx.deep_resolve(ty);
        self.encode_resolved(&r, span)
    }

    fn encode_resolved(&mut self, ty: &InfType, span: Span) -> Type {
        match ty {
            InfType::Var(id) => {
                self.var_spans.entry(*id).or_insert(span);
                Type::Scalar(ScalarType(format!("{VAR_PREFIX}{id}")))
            }
            InfType::Error => Type::Unit,
            InfType::Scalar(s) => Type::Scalar(s.clone()),
            InfType::Maybe(t) => Type::maybe(self.encode_resolved(t, span)),
            InfType::List(t) => Type::list(self.encode_resolved(t, span)),
            InfType::Unit => Type::Unit,
            InfType::Tuple(ts) => {
                Type::Tuple(ts.iter().map(|t| self.encode_resolved(t, span)).collect())
            }
            InfType::Struct { id, name, args } => Type::Struct {
                id: *id,
                name: name.clone(),
                args: args.iter().map(|t| self.encode_resolved(t, span)).collect(),
            },
            InfType::Enum { id, name, args } => Type::Enum {
                id: *id,
                name: name.clone(),
                args: args.iter().map(|t| self.encode_resolved(t, span)).collect(),
            },
            InfType::Record(r) => Type::Record(rpcql_core::RecordType::new(
                r.iter()
                    .map(|(k, v)| (k.clone(), self.encode_resolved(v, span)))
                    .collect(),
            )),
            InfType::Rel(r) => Type::rel(self.encode_resolved(r, span)),
            InfType::First(r) => Type::first(self.encode_resolved(r, span)),
            InfType::One(r) => Type::one(self.encode_resolved(r, span)),
            InfType::Mod(t) => Type::mod_ty(self.encode_resolved(t, span)),
            InfType::Materialized(t) => self.encode_resolved(t, span),
            InfType::Ptr(t) => Type::Ptr(Box::new(self.encode_resolved(t, span))),
            InfType::Fn { param, ret } => Type::Fn {
                param: Box::new(self.encode_resolved(param, span)),
                ret: Box::new(self.encode_resolved(ret, span)),
            },
            InfType::Callback { param, ret } => Type::Callback {
                param: Box::new(self.encode_resolved(param, span)),
                ret: Box::new(self.encode_resolved(ret, span)),
            },
            InfType::TypeParam { index, name } => Type::TypeParam {
                index: *index,
                name: name.clone(),
            },
        }
    }

    fn finalize_type(&mut self, ty: &mut Type, fallback_span: Span) {
        match ty {
            Type::Scalar(s) => {
                if let Some(rest) = s.0.strip_prefix(VAR_PREFIX) {
                    if let Ok(id) = rest.parse::<u32>() {
                        let span = self.var_spans.get(&id).copied().unwrap_or(fallback_span);
                        match self.tctx.to_core(&InfType::Var(id)) {
                            Ok(resolved) => *ty = resolved,
                            Err(msg) => {
                                if self.errors.is_empty() {
                                    self.error(span, msg);
                                }
                                *ty = Type::Unit;
                            }
                        }
                    }
                }
            }
            Type::Maybe(inner) => {
                self.finalize_type(inner, fallback_span);
                if matches!(inner.as_ref(), Type::Maybe(_)) {
                    let inner_owned = std::mem::replace(inner.as_mut(), Type::Unit);
                    *ty = inner_owned;
                }
            }
            Type::List(t)
            | Type::Rel(t)
            | Type::First(t)
            | Type::One(t)
            | Type::Mod(t)
            | Type::Ptr(t) => self.finalize_type(t, fallback_span),
            Type::Tuple(ts) => {
                for t in ts {
                    self.finalize_type(t, fallback_span);
                }
            }
            Type::Struct { args, .. } | Type::Enum { args, .. } => {
                for t in args {
                    self.finalize_type(t, fallback_span);
                }
            }
            Type::Record(r) => {
                for v in r.fields.values_mut() {
                    self.finalize_type(v, fallback_span);
                }
            }
            Type::Fn { param, ret } | Type::Callback { param, ret } => {
                self.finalize_type(param, fallback_span);
                self.finalize_type(ret, fallback_span);
            }
            Type::Unit | Type::TypeParam { .. } => {}
        }
    }

    fn finalize_block(&mut self, block: &mut BlockIr, span: Span) {
        let diverges = block_diverges(block);
        for stmt in &mut block.stmts {
            self.finalize_stmt(stmt, span);
        }
        if let Some(tail) = &mut block.tail {
            self.finalize_expr(tail, span);
        }
        if diverges && self.is_unresolved_var_type(&block.ty) {
            block.ty = Type::Unit;
        } else {
            self.finalize_type(&mut block.ty, span);
        }
    }

    fn finalize_stmt(&mut self, stmt: &mut StmtIr, span: Span) {
        match stmt {
            StmtIr::Let { value, .. } => self.finalize_expr(value, span),
            StmtIr::LetElse {
                value, else_block, ..
            } => {
                self.finalize_expr(value, span);
                self.finalize_block(else_block, span);
            }
            StmtIr::Assign { value, .. } => self.finalize_expr(value, span),
            StmtIr::Return(Some(e)) => self.finalize_expr(e, span),
            StmtIr::Return(None) | StmtIr::Break | StmtIr::Continue => {}
            StmtIr::Expr(e) => self.finalize_expr(e, span),
        }
    }

    fn is_unresolved_var_type(&mut self, ty: &Type) -> bool {
        if let Type::Scalar(s) = ty
            && let Some(rest) = s.0.strip_prefix(VAR_PREFIX)
            && let Ok(id) = rest.parse::<u32>()
        {
            return matches!(self.tctx.resolve(&InfType::Var(id)), InfType::Var(_));
        }
        false
    }

    fn finalize_expr(&mut self, expr: &mut ExprIr, span: Span) {
        if expr_diverges(expr) && self.is_unresolved_var_type(&expr.ty) {
            expr.ty = Type::Unit;
        } else {
            self.finalize_type(&mut expr.ty, span);
        }
        match &mut expr.kind {
            ExprIrKind::Literal(_)
            | ExprIrKind::Local(_)
            | ExprIrKind::Table(_)
            | ExprIrKind::FnRef(_)
            | ExprIrKind::Builtin(_)
            | ExprIrKind::EnumTupleCtor { .. }
            | ExprIrKind::AddrOfPlace(_)
            | ExprIrKind::ModNoop => {}
            ExprIrKind::EnumVariant { fields, .. } => match fields {
                EnumVariantInitIr::Unit => {}
                EnumVariantInitIr::Tuple(es) => {
                    for e in es {
                        self.finalize_expr(e, span);
                    }
                }
                EnumVariantInitIr::Struct(fs) => {
                    for (_, e) in fs {
                        self.finalize_expr(e, span);
                    }
                }
            },
            ExprIrKind::StructLit { fields, .. } | ExprIrKind::RecordLit(fields) => {
                for (_, e) in fields {
                    self.finalize_expr(e, span);
                }
            }
            ExprIrKind::ListLit(es) | ExprIrKind::TupleLit(es) => {
                for e in es {
                    self.finalize_expr(e, span);
                }
            }
            ExprIrKind::FieldAccess { base, .. }
            | ExprIrKind::TupleAccess { base, .. }
            | ExprIrKind::Unary { expr: base, .. }
            | ExprIrKind::Cast { expr: base, .. }
            | ExprIrKind::AddrOfValue(base)
            | ExprIrKind::Deref(base) => self.finalize_expr(base, span),
            ExprIrKind::Binary { left, right, .. } => {
                self.finalize_expr(left, span);
                self.finalize_expr(right, span);
            }
            ExprIrKind::Call { callee, arg } => {
                self.finalize_expr(callee, span);
                self.finalize_expr(arg, span);
            }
            ExprIrKind::Lambda {
                param_type, body, ..
            } => {
                self.finalize_type(param_type, span);
                self.finalize_expr(body, span);
            }
            ExprIrKind::QueryCallback(cb) => self.finalize_callback(cb, span),
            ExprIrKind::Block(b) => self.finalize_block(b, span),
            ExprIrKind::If {
                cond,
                then_block,
                else_expr,
            } => {
                self.finalize_expr(cond, span);
                self.finalize_block(then_block, span);
                if let Some(e) = else_expr {
                    self.finalize_expr(e, span);
                }
            }
            ExprIrKind::IfLet {
                value,
                then_block,
                else_expr,
                ..
            } => {
                self.finalize_expr(value, span);
                self.finalize_block(then_block, span);
                if let Some(e) = else_expr {
                    self.finalize_expr(e, span);
                }
            }
            ExprIrKind::Match { scrutinee, arms } => {
                self.finalize_expr(scrutinee, span);
                for arm in arms {
                    if let Some(g) = &mut arm.guard {
                        self.finalize_expr(g, span);
                    }
                    self.finalize_expr(&mut arm.body, span);
                }
            }
            ExprIrKind::While { cond, body } => {
                self.finalize_expr(cond, span);
                self.finalize_block(body, span);
            }
            ExprIrKind::For { iter, body, .. } => {
                self.finalize_expr(iter, span);
                self.finalize_block(body, span);
            }
            ExprIrKind::RelOp { base, op } => {
                self.finalize_expr(base, span);
                match op {
                    RelOpIr::Filter { pred } => self.finalize_expr(pred, span),
                    RelOpIr::Map { proj } => self.finalize_expr(proj, span),
                    RelOpIr::Join {
                        right,
                        pred,
                        proj,
                        merged_keys,
                        ..
                    } => {
                        self.finalize_expr(right, span);
                        if let Some(p) = pred {
                            self.finalize_expr(p, span);
                        }
                        if let Some(p) = proj {
                            self.finalize_expr(p, span);
                        }
                        for (_, t) in merged_keys {
                            self.finalize_type(t, span);
                        }
                    }
                    RelOpIr::GroupBy { proj, .. }
                    | RelOpIr::Aggregate { proj }
                    | RelOpIr::Window { proj, .. } => {
                        self.finalize_callback(proj, span);
                    }
                    RelOpIr::Sort { .. } | RelOpIr::Distinct => {}
                    RelOpIr::Limit { count } | RelOpIr::Offset { count } => {
                        self.finalize_expr(count, span);
                    }
                    RelOpIr::SetOp { right, .. } => self.finalize_expr(right, span),
                }
            }
            ExprIrKind::Insert { base, source } => {
                self.finalize_expr(base, span);
                match source {
                    InsertSourceIr::Values(cb) => self.finalize_callback(cb, span),
                    InsertSourceIr::Rel(rel_expr) => self.finalize_expr(rel_expr, span),
                    InsertSourceIr::Struct { expr, columns }
                    | InsertSourceIr::List { expr, columns } => {
                        self.finalize_expr(expr, span);
                        for (_, ty) in columns {
                            self.finalize_type(ty, span);
                        }
                    }
                }
            }
            ExprIrKind::Update { base, updater } => {
                self.finalize_expr(base, span);
                self.finalize_expr(updater, span);
            }
            ExprIrKind::UpdateFrom {
                base,
                source,
                pred,
                updater,
            } => {
                self.finalize_expr(base, span);
                self.finalize_expr(source, span);
                self.finalize_expr(pred, span);
                self.finalize_expr(updater, span);
            }
            ExprIrKind::Delete { base }
            | ExprIrKind::First(base)
            | ExprIrKind::One(base)
            | ExprIrKind::Lock { base, .. } => {
                self.finalize_expr(base, span);
            }
            ExprIrKind::OnConflict { base, updater, .. } => {
                self.finalize_expr(base, span);
                if let Some(u) = updater {
                    self.finalize_expr(u, span);
                }
            }
            ExprIrKind::Returning { base, proj } => {
                self.finalize_expr(base, span);
                self.finalize_expr(proj, span);
            }
            ExprIrKind::ExecQuery { args, .. } | ExprIrKind::ExecModify { args, .. } => {
                for a in args {
                    self.finalize_expr(a, span);
                }
            }
            ExprIrKind::SeedTable { rows, .. } => {
                for row in rows {
                    for (_, e) in row {
                        self.finalize_expr(e, span);
                    }
                }
            }
            ExprIrKind::Assert { args, message, .. } => {
                for a in args {
                    self.finalize_expr(a, span);
                }
                if let Some(m) = message {
                    self.finalize_expr(m, span);
                }
            }
            ExprIrKind::AssertErr { expr } => {
                self.finalize_expr(expr, span);
            }
        }
    }

    fn finalize_callback(&mut self, cb: &mut QueryCallbackIr, span: Span) {
        self.finalize_type(&mut cb.param_type, span);
        self.finalize_scalar(&mut cb.body, span);
        for cap in &mut cb.captures {
            self.finalize_type(&mut cap.ty, span);
        }
    }

    fn finalize_scalar(&mut self, s: &mut ScalarIr, span: Span) {
        self.finalize_type(&mut s.ty, span);
        match &mut s.kind {
            ScalarIrKind::Literal(_)
            | ScalarIrKind::Col { .. }
            | ScalarIrKind::Row(_)
            | ScalarIrKind::Capture(_)
            | ScalarIrKind::Param(_) => {}
            ScalarIrKind::Unary { expr, .. }
            | ScalarIrKind::IsUnknown(expr)
            | ScalarIrKind::Cast { expr, .. }
            | ScalarIrKind::InCapture { expr, .. }
            | ScalarIrKind::InParam { expr, .. } => self.finalize_scalar(expr, span),
            ScalarIrKind::Binary { left, right, .. } => {
                self.finalize_scalar(left, span);
                self.finalize_scalar(right, span);
            }
            ScalarIrKind::InList { expr, items } => {
                self.finalize_scalar(expr, span);
                for it in items {
                    self.finalize_scalar(it, span);
                }
            }
            ScalarIrKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.finalize_scalar(cond, span);
                self.finalize_scalar(then_expr, span);
                self.finalize_scalar(else_expr, span);
            }
            ScalarIrKind::HostCall { args, .. }
            | ScalarIrKind::CallbackCall { args, .. }
            | ScalarIrKind::WindowCall { args, .. }
            | ScalarIrKind::Tuple(args) => {
                for a in args {
                    self.finalize_scalar(a, span);
                }
            }
            ScalarIrKind::TupleIndex { expr, .. } | ScalarIrKind::Field { expr, .. } => {
                self.finalize_scalar(expr, span);
            }
            ScalarIrKind::Agg { arg: Some(a), .. } => self.finalize_scalar(a, span),
            ScalarIrKind::Agg { arg: None, .. } => {}
            ScalarIrKind::RecordLit(fs) => {
                for (_, e) in fs {
                    self.finalize_scalar(e, span);
                }
            }
            ScalarIrKind::RecordUpdate { base, assigns, .. } => {
                self.finalize_scalar(base, span);
                for (_, e) in assigns {
                    self.finalize_scalar(e, span);
                }
            }
        }
    }

    // ---- Pass 1..4 driver ----

    fn run_graph(&mut self, graph: &ModuleGraph) -> (CompiledModule, HashMap<String, Span>) {
        let mut root_exports = ModuleExports::default();
        let mut root_imported_entries = Vec::new();
        let mut root_imported_mods = Vec::new();

        for mod_path in &graph.topo_order {
            let Some(loaded) = graph.modules.get(mod_path) else {
                continue;
            };
            let exports = self.check_single_module(mod_path.clone(), &loaded.program);
            if mod_path == &graph.root {
                root_exports = exports.clone();
                root_imported_entries = std::mem::take(&mut self.imported_entries);
                root_imported_mods = std::mem::take(&mut self.imported_mod_decls);
            }
            self.module_exports.insert(mod_path.clone(), exports);
        }

        // Assemble exported queries and modifications from the root module only.
        self.current_module = graph.root.clone();
        let mut exported_queries: Vec<ScriptQuery> = Vec::new();
        let mut exported_mods: Vec<ScriptMod> = Vec::new();
        let mut entry_spans: HashMap<String, Span> = HashMap::new();
        let mut seen_names: HashSet<(ModulePath, String)> = HashSet::new();
        let mut seen_sources: HashSet<(ModulePath, String, bool)> = HashSet::new();

        // Entrypoints declared directly in the root module export flat at `module: []`.
        for mut q in root_exports.queries {
            let local_name = q.name.clone();
            let span = root_exports
                .query_spans
                .get(&local_name)
                .copied()
                .unwrap_or_default();
            seen_names.insert((Vec::new(), local_name.clone()));
            seen_sources.insert((graph.root.clone(), local_name.clone(), true));
            q.id = QueryId(exported_queries.len() as u32);
            q.module = Vec::new();
            q.name = local_name.clone();
            entry_spans.insert(local_name, span);
            exported_queries.push(q);
        }
        for mut m in root_exports.modifications {
            let local_name = m.name.clone();
            let span = root_exports
                .mod_spans
                .get(&local_name)
                .copied()
                .unwrap_or_default();
            seen_names.insert((Vec::new(), local_name.clone()));
            seen_sources.insert((graph.root.clone(), local_name.clone(), false));
            m.id = ModId(exported_mods.len() as u32);
            m.module = Vec::new();
            m.name = local_name.clone();
            entry_spans.insert(local_name, span);
            exported_mods.push(m);
        }

        // Directly imported entrypoints (`import a::b::q [as alias];`) export flat at `module: []`.
        for (src_mod, sym_name, alias, span) in root_imported_entries {
            let export_name = alias.unwrap_or_else(|| sym_name.clone());
            let Some(src_exports) = self.module_exports.get(&src_mod).cloned() else {
                continue;
            };
            if let Some(mut q) = src_exports
                .queries
                .iter()
                .find(|q| q.name == sym_name)
                .cloned()
            {
                if !seen_sources.insert((src_mod.clone(), sym_name.clone(), true)) {
                    self.error(
                        span,
                        format!(
                            "query `{}::{sym_name}` is already exported",
                            format_mod_path(&src_mod)
                        ),
                    );
                    continue;
                }
                if !seen_names.insert((Vec::new(), export_name.clone())) {
                    self.error(
                        span,
                        format!("duplicate exported entrypoint `{export_name}` in root module"),
                    );
                    continue;
                }
                q.id = QueryId(exported_queries.len() as u32);
                q.module = Vec::new();
                q.name = export_name.clone();
                entry_spans.insert(export_name, span);
                exported_queries.push(q);
            } else if let Some(mut m) = src_exports
                .modifications
                .iter()
                .find(|m| m.name == sym_name)
                .cloned()
            {
                if !seen_sources.insert((src_mod.clone(), sym_name.clone(), false)) {
                    self.error(
                        span,
                        format!(
                            "modify `{}::{sym_name}` is already exported",
                            format_mod_path(&src_mod)
                        ),
                    );
                    continue;
                }
                if !seen_names.insert((Vec::new(), export_name.clone())) {
                    self.error(
                        span,
                        format!("duplicate exported entrypoint `{export_name}` in root module"),
                    );
                    continue;
                }
                m.id = ModId(exported_mods.len() as u32);
                m.module = Vec::new();
                m.name = export_name.clone();
                entry_spans.insert(export_name, span);
                exported_mods.push(m);
            }
        }

        // Module imports (`import a::b [as alias];`) export that module's own entrypoints under `export_module`.
        for (src_mod, alias, span) in root_imported_mods {
            let export_module = match alias {
                Some(a) => vec![a],
                None => src_mod.clone(),
            };
            let Some(src_exports) = self.module_exports.get(&src_mod).cloned() else {
                continue;
            };
            for mut q in src_exports.queries {
                let sym_name = q.name.clone();
                if !seen_sources.insert((src_mod.clone(), sym_name.clone(), true)) {
                    self.error(
                        span,
                        format!(
                            "query `{}::{sym_name}` is already exported",
                            format_mod_path(&src_mod)
                        ),
                    );
                    continue;
                }
                if !seen_names.insert((export_module.clone(), sym_name.clone())) {
                    self.error(
                        span,
                        format!(
                            "duplicate exported entrypoint `{}`",
                            qualify_name(&export_module, &sym_name, "::")
                        ),
                    );
                    continue;
                }
                let qname = qualify_name(&export_module, &sym_name, "::");
                q.id = QueryId(exported_queries.len() as u32);
                q.module = export_module.clone();
                q.name = qname.clone();
                entry_spans.insert(qname, span);
                exported_queries.push(q);
            }
            for mut m in src_exports.modifications {
                let sym_name = m.name.clone();
                if !seen_sources.insert((src_mod.clone(), sym_name.clone(), false)) {
                    self.error(
                        span,
                        format!(
                            "modify `{}::{sym_name}` is already exported",
                            format_mod_path(&src_mod)
                        ),
                    );
                    continue;
                }
                if !seen_names.insert((export_module.clone(), sym_name.clone())) {
                    self.error(
                        span,
                        format!(
                            "duplicate exported entrypoint `{}`",
                            qualify_name(&export_module, &sym_name, "::")
                        ),
                    );
                    continue;
                }
                let mname = qualify_name(&export_module, &sym_name, "::");
                m.id = ModId(exported_mods.len() as u32);
                m.module = export_module.clone();
                m.name = mname.clone();
                entry_spans.insert(mname, span);
                exported_mods.push(m);
            }
        }

        let structs = self
            .struct_order
            .iter()
            .filter_map(|id| self.structs.get(id).cloned())
            .collect();
        let enums = self
            .enum_order
            .iter()
            .filter_map(|id| self.enums.get(id).cloned())
            .collect();
        let functions = std::mem::take(&mut self.all_functions);

        (
            CompiledModule {
                format_version: FORMAT_VERSION,
                dialect: self.dialect.name().to_string(),
                schema: self.catalog.clone(),
                referenced_schema: Catalog::new(),
                structs,
                enums,
                functions,
                queries: exported_queries,
                modifications: exported_mods,
            },
            entry_spans,
        )
    }

    fn check_single_module(&mut self, mod_path: ModulePath, program: &ast::Program) -> ModuleExports {
        self.current_module = mod_path.clone();
        self.type_ns.clear();
        self.type_aliases.clear();
        self.resolving_aliases.clear();
        self.imported_modules.clear();
        self.imported_entries.clear();
        self.imported_mod_decls.clear();
        self.fns.clear();
        self.fn_decls.clear();
        self.queries.clear();
        self.query_decls.clear();
        self.modifications.clear();
        self.modify_decls.clear();
        self.scopes = vec![Scope::default()];
        self.pending_tuple_checks.clear();
        self.pending_field_checks.clear();
        self.deferred_field_vars.clear();
        self.pending_op_checks.clear();
        self.pending_eq_checks.clear();
        self.pending_bool3_checks.clear();
        self.pending_capture_checks.clear();
        self.pending_mod_noop_checks.clear();
        self.resolving_pending_ops = false;
        self.resolving_pending_eqs = false;
        self.pending_struct_decls.clear();
        self.pending_enum_decls.clear();
        self.pending_fn_decls.clear();
        self.resolving_structs.clear();
        self.resolving_enums.clear();
        self.resolving_fns.clear();
        self.pending_fn_bodies.clear();
        self.checked_fns.clear();
        self.checking_fns.clear();
        self.own_fns.clear();
        self.semantics = (self.collect_semantics_for.as_ref() == Some(&mod_path))
            .then(SemanticIndex::default);
        let initial_errors = self.errors.len();
        let cur_mod_opt = mod_opt(&mod_path);

        let mut struct_decls = Vec::new();
        let mut enum_decls = Vec::new();
        let mut top_values = HashSet::new();
        let mut own_types: HashMap<String, TypeEntry> = HashMap::new();

        // Pass 1: register top-level imports and item names.
        for item in &program.items {
            match item {
                ast::Item::Import(imp) => self.apply_import(imp, true, Some(&mut top_values)),
                ast::Item::TypeAlias(ta) => {
                    let idx = self.type_aliases.len();
                    if self
                        .type_ns
                        .insert(ta.name.node.clone(), TypeEntry::Alias(idx))
                        .is_some()
                    {
                        self.error(ta.name.span, format!("duplicate type `{}`", ta.name.node));
                    }
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            ta.name.span,
                            Symbol {
                                name: ta.name.node.clone(),
                                kind: SymbolKind::TypeAlias,
                                def_span: Some(ta.name.span),
                                owner: None,
                                doc: ta.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.type_aliases.push(ta.clone());
                }
                ast::Item::Struct(sd) => {
                    let id = StructId(self.struct_order.len() as u32);
                    if self
                        .type_ns
                        .insert(sd.name.node.clone(), TypeEntry::Struct(id))
                        .is_some()
                    {
                        self.error(sd.name.span, format!("duplicate type `{}`", sd.name.node));
                    }
                    own_types.insert(sd.name.node.clone(), TypeEntry::Struct(id));
                    self.struct_arities.insert(id, sd.type_params.len());
                    self.struct_spans.insert(id, sd.name.span);
                    self.struct_modules.insert(id, mod_path.clone());
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            sd.name.span,
                            Symbol {
                                name: sd.name.node.clone(),
                                kind: SymbolKind::Struct,
                                def_span: Some(sd.name.span),
                                owner: None,
                                doc: sd.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.struct_order.push(id);
                    self.pending_struct_decls.insert(id, sd.clone());
                    struct_decls.push((id, sd.clone()));
                }
                ast::Item::Enum(ed) => {
                    let id = EnumId(self.enum_order.len() as u32);
                    if self
                        .type_ns
                        .insert(ed.name.node.clone(), TypeEntry::Enum(id))
                        .is_some()
                    {
                        self.error(ed.name.span, format!("duplicate type `{}`", ed.name.node));
                    }
                    own_types.insert(ed.name.node.clone(), TypeEntry::Enum(id));
                    self.enum_arities.insert(id, ed.type_params.len());
                    self.enum_spans.insert(id, ed.name.span);
                    self.enum_modules.insert(id, mod_path.clone());
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            ed.name.span,
                            Symbol {
                                name: ed.name.node.clone(),
                                kind: SymbolKind::Enum,
                                def_span: Some(ed.name.span),
                                owner: None,
                                doc: ed.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.enum_order.push(id);
                    self.pending_enum_decls.insert(id, ed.clone());
                    enum_decls.push((id, ed.clone()));
                }
                ast::Item::Fn(fd) => {
                    if !top_values.insert(fd.name.node.clone()) {
                        self.error(fd.name.span, format!("duplicate function `{}`", fd.name.node));
                    }
                    let fid = FnId(self.next_fn_id);
                    self.next_fn_id += 1;
                    self.fn_spans.insert(fid, (fd.name.span, fd.doc.clone()));
                    self.fn_modules.insert(fid, mod_path.clone());
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            fd.name.span,
                            Symbol {
                                name: fd.name.node.clone(),
                                kind: SymbolKind::Function,
                                def_span: Some(fd.name.span),
                                owner: None,
                                doc: fd.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.pending_fn_decls
                        .entry(fd.name.node.clone())
                        .or_insert_with(|| (fid, fd.clone()));
                    self.fn_decls.push((fid, fd.clone()));
                }
                ast::Item::Query(qd) => {
                    if !top_values.insert(qd.name.node.clone()) {
                        self.error(qd.name.span, format!("duplicate query `{}`", qd.name.node));
                    }
                    let qid = QueryId(self.next_query_id);
                    self.next_query_id += 1;
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            qd.name.span,
                            Symbol {
                                name: qd.name.node.clone(),
                                kind: SymbolKind::Query,
                                def_span: Some(qd.name.span),
                                owner: None,
                                doc: qd.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.query_decls.push((qid, qd.clone()));
                }
                ast::Item::Modify(md) => {
                    if !top_values.insert(md.name.node.clone()) {
                        self.error(md.name.span, format!("duplicate modify `{}`", md.name.node));
                    }
                    let mid = ModId(self.next_mod_id);
                    self.next_mod_id += 1;
                    if let Some(sem) = &mut self.semantics {
                        sem.record_definition(
                            md.name.span,
                            Symbol {
                                name: md.name.node.clone(),
                                kind: SymbolKind::Modify,
                                def_span: Some(md.name.span),
                                owner: None,
                                doc: md.doc.clone(),
                                module: cur_mod_opt.clone(),
                            },
                        );
                    }
                    self.modify_decls.push((mid, md.clone()));
                }
                ast::Item::Suite(_) => {}
            }
        }

        // Pass 2a: resolve struct fields and enum variants (supports forward `typeof(...)` via on-demand helpers).
        for (id, _) in &struct_decls {
            self.ensure_struct_def(*id);
        }

        for (id, _) in &enum_decls {
            self.ensure_enum_def(*id);
        }

        // Validate all type aliases eagerly (detects cycles / invalid updates even if unused),
        // and store their resolved bodies for cross-module imports.
        let aliases_clone = self.type_aliases.clone();
        for ta in &aliases_clone {
            let mut tp = HashMap::new();
            for (i, p) in ta.type_params.iter().enumerate() {
                tp.insert(p.node.clone(), i as u32);
            }
            self.current_type_params = tp;
            self.resolving_aliases.insert(ta.name.node.clone());
            let body = self.resolve_type_expr(&ta.ty);
            self.resolving_aliases.remove(&ta.name.node);
            self.current_type_params.clear(); self.type_param_spans.clear();
            let ridx = self.resolved_aliases.len();
            self.resolved_aliases.push(ResolvedAlias {
                module: mod_path.clone(),
                name: ta.name.node.clone(),
                type_params: ta.type_params.iter().map(|p| p.node.clone()).collect(),
                body,
                span: ta.name.span,
                doc: ta.doc.clone(),
            });
            own_types.insert(ta.name.node.clone(), TypeEntry::ResolvedAlias(ridx));
        }

        // Pass 2b: resolve fn & query signatures (supports forward `typeof(f())` via `ensure_fn_sig`).
        let fn_decls = self.fn_decls.clone();
        for (_, fd) in &fn_decls {
            self.ensure_fn_sig(&fd.name.node);
        }

        let query_decls = self.query_decls.clone();
        for (id, qd) in &query_decls {
            let id = *id;
            let mut tp = HashMap::new();
            let mut tp_names = Vec::new();
            for (i, p) in qd.type_params.iter().enumerate() {
                if tp.insert(p.node.clone(), i as u32).is_some() {
                    self.error(p.span, format!("duplicate type parameter `{}`", p.node));
                }
                if let Some(sem) = &mut self.semantics {
                    self.type_param_spans.insert(p.node.clone(), p.span);
                    sem.record_definition(
                        p.span,
                        Symbol {
                            name: p.node.clone(),
                            kind: SymbolKind::TypeParam,
                            def_span: Some(p.span),
                            owner: None,
                            doc: None,
                            module: cur_mod_opt.clone(),
                        },
                    );
                }
                tp_names.push(p.node.clone());
            }
            self.current_type_params = tp;
            let mut named_params = Vec::new();
            let mut param_tys = Vec::new();
            for (pi, p) in qd.params.iter().enumerate() {
                let pty = self.resolve_type_expr(&p.ty);
                self.check_rpc_serializable(&pty, p.ty.span);
                let pname = match &p.pattern.kind {
                    PatternKind::Binding(ident) => ident.node.clone(),
                    _ => format!("arg{pi}"),
                };
                named_params.push((pname, pty.clone()));
                param_tys.push(pty);
            }
            let param_ty = pack_param_types(&param_tys);
            let ret_ty = match &qd.ret_type {
                Some(rt) => self.resolve_type_expr(rt),
                None => self.tctx.fresh_var(),
            };
            self.current_type_params.clear(); self.type_param_spans.clear();
            self.queries.insert(
                qd.name.node.clone(),
                QuerySigInfo {
                    id,
                    type_params: tp_names,
                    named_params,
                    param_ty,
                    ret_ty,
                },
            );
        }

        let modify_decls = self.modify_decls.clone();
        for (id, md) in &modify_decls {
            let id = *id;
            let mut tp = HashMap::new();
            let mut tp_names = Vec::new();
            for (i, p) in md.type_params.iter().enumerate() {
                if tp.insert(p.node.clone(), i as u32).is_some() {
                    self.error(p.span, format!("duplicate type parameter `{}`", p.node));
                }
                if let Some(sem) = &mut self.semantics {
                    self.type_param_spans.insert(p.node.clone(), p.span);
                    sem.record_definition(
                        p.span,
                        Symbol {
                            name: p.node.clone(),
                            kind: SymbolKind::TypeParam,
                            def_span: Some(p.span),
                            owner: None,
                            doc: None,
                            module: cur_mod_opt.clone(),
                        },
                    );
                }
                tp_names.push(p.node.clone());
            }
            self.current_type_params = tp;
            let mut named_params = Vec::new();
            let mut param_tys = Vec::new();
            for (pi, p) in md.params.iter().enumerate() {
                let pty = self.resolve_type_expr(&p.ty);
                self.check_rpc_serializable(&pty, p.ty.span);
                let pname = match &p.pattern.kind {
                    PatternKind::Binding(ident) => ident.node.clone(),
                    _ => format!("arg{pi}"),
                };
                named_params.push((pname, pty.clone()));
                param_tys.push(pty);
            }
            let param_ty = pack_param_types(&param_tys);
            let ret_ty = match &md.ret_type {
                Some(rt) => self.resolve_type_expr(rt),
                None => self.tctx.fresh_var(),
            };
            self.current_type_params.clear(); self.type_param_spans.clear();
            self.modifications.insert(
                md.name.node.clone(),
                ModSigInfo {
                    id,
                    type_params: tp_names,
                    named_params,
                    param_ty,
                    ret_ty,
                },
            );
        }

        // Pass 3: check & lower fn, query, and modify bodies.
        for (fid, fd) in &fn_decls {
            self.pending_fn_bodies.insert(*fid, fd.clone());
        }
        let mut functions = Vec::new();
        let mut fn_ret_tys = Vec::new();
        for (fid, fd) in &fn_decls {
            let (sfn, ret_ty) = if let Some(done) = self.checked_fns.remove(fid) {
                done
            } else {
                self.pending_fn_bodies.remove(fid);
                let sig = self.fns[&fd.name.node].clone();
                self.checking_fns.insert(*fid);
                let res = self.check_fn(fd, &sig);
                self.checking_fns.remove(fid);
                res
            };
            functions.push(sfn);
            fn_ret_tys.push((ret_ty, fd.span));
        }

        let mut queries = Vec::new();
        let mut query_ret_tys = Vec::new();
        let mut query_spans = HashMap::new();
        for (_, qd) in &query_decls {
            let sig = self.queries[&qd.name.node].clone();
            let (sq, ret_ty) = self.check_query(qd, &sig);
            query_spans.insert(qd.name.node.clone(), qd.name.span);
            queries.push(sq);
            query_ret_tys.push((ret_ty, qd.span));
        }

        let mut modifications = Vec::new();
        let mut mod_ret_tys = Vec::new();
        let mut mod_spans = HashMap::new();
        for (_, md) in &modify_decls {
            let sig = self.modifications[&md.name.node].clone();
            let (sm, ret_ty) = self.check_modify(md, &sig);
            mod_spans.insert(md.name.node.clone(), md.name.span);
            modifications.push(sm);
            mod_ret_tys.push((ret_ty, md.span));
        }

        self.drain_pending_checks();

        // Pass 4: finalize all encoded type variables across the module.
        for (sfn, (ret_ty, span)) in functions.iter_mut().zip(fn_ret_tys.iter()) {
            let rt = self.encode_type(ret_ty, *span);
            sfn.return_type = rt;
            self.finalize_type(&mut sfn.param_type, *span);
            self.finalize_type(&mut sfn.return_type, *span);
            for loc in &mut sfn.locals {
                self.finalize_type(&mut loc.ty, *span);
            }
            self.finalize_block(&mut sfn.body, *span);
        }

        for (sq, (ret_ty, span)) in queries.iter_mut().zip(query_ret_tys.iter()) {
            let rt = self.encode_type(ret_ty, *span);
            sq.return_type = rt;
            self.finalize_type(&mut sq.param_type, *span);
            self.finalize_type(&mut sq.return_type, *span);
            for (_, pty) in &mut sq.named_params {
                self.finalize_type(pty, *span);
            }
            for loc in &mut sq.locals {
                self.finalize_type(&mut loc.ty, *span);
            }
            self.finalize_block(&mut sq.body, *span);

            // Verify query returns an RPC-serializable value (may contain `rel`, `First`, `One`).
            if self.errors.len() == initial_errors {
                let rty = sq.return_type.clone();
                let mut visiting = HashSet::new();
                self.check_query_return_type(&rty, *span, &sq.name, false, &mut visiting);
            }
        }

        for (sm, (ret_ty, span)) in modifications.iter_mut().zip(mod_ret_tys.iter()) {
            let rt = self.encode_type(ret_ty, *span);
            sm.return_type = rt;
            self.finalize_type(&mut sm.param_type, *span);
            self.finalize_type(&mut sm.return_type, *span);
            for (_, pty) in &mut sm.named_params {
                self.finalize_type(pty, *span);
            }
            for loc in &mut sm.locals {
                self.finalize_type(&mut loc.ty, *span);
            }
            self.finalize_block(&mut sm.body, *span);

            // Verify modify returns `mod int` or a concrete `mod rel R`, `mod First<R>`, or `mod One<R>`.
            if self.errors.len() == initial_errors {
                let valid = match &sm.return_type {
                    Type::Mod(inner) => match inner.row_cardinality_and_type() {
                        Some((_, row_ty)) => {
                            matches!(row_ty, Type::Record(_)) && !row_ty.has_type_params()
                        }
                        None => inner.is_int(),
                    },
                    _ => false,
                };
                if !valid {
                    self.error(
                        *span,
                        format!(
                            "modify `{}` must return `mod int` or a concrete `mod rel {{...}}`, `mod First<{{...}}>`, or `mod One<{{...}}>`, found `{}`",
                            sm.name, sm.return_type
                        ),
                    );
                }
            }
        }

        if let Some(mut sem) = self.semantics.take() {
            for (_, fd) in &self.fn_decls {
                if let Some(sig) = self.fns.get(&fd.name.node) {
                    let tp = if sig.type_params.is_empty() {
                        String::new()
                    } else {
                        format!("<{}>", sig.type_params.join(", "))
                    };
                    let params = format_decl_params(&fd.params, &sig.param_ty, &self.tctx);
                    let ret = self.tctx.fmt(&sig.ret_ty);
                    sem.signatures
                        .insert(fd.name.span, format!("fn {}{tp}({params}) -> {ret}", fd.name.node));
                    sem.return_types.insert(fd.name.span, sig.ret_ty.clone());
                }
            }
            for (_, qd) in &self.query_decls {
                if let Some(sig) = self.queries.get(&qd.name.node) {
                    let tp = if sig.type_params.is_empty() {
                        String::new()
                    } else {
                        format!("<{}>", sig.type_params.join(", "))
                    };
                    let params: Vec<String> = sig
                        .named_params
                        .iter()
                        .map(|(n, t)| format!("{n}: {}", self.tctx.fmt(t)))
                        .collect();
                    let ret = self.tctx.fmt(&sig.ret_ty);
                    sem.signatures.insert(
                        qd.name.span,
                        format!("query {}{tp}({}) -> {ret}", qd.name.node, params.join(", ")),
                    );
                    sem.return_types.insert(qd.name.span, sig.ret_ty.clone());
                }
            }
            for (_, md) in &self.modify_decls {
                if let Some(sig) = self.modifications.get(&md.name.node) {
                    let tp = if sig.type_params.is_empty() {
                        String::new()
                    } else {
                        format!("<{}>", sig.type_params.join(", "))
                    };
                    let params: Vec<String> = sig
                        .named_params
                        .iter()
                        .map(|(n, t)| format!("{n}: {}", self.tctx.fmt(t)))
                        .collect();
                    let ret = self.tctx.fmt(&sig.ret_ty);
                    sem.signatures.insert(
                        md.name.span,
                        format!("modify {}{tp}({}) -> {ret}", md.name.node, params.join(", ")),
                    );
                    sem.return_types.insert(md.name.span, sig.ret_ty.clone());
                }
            }
            sem.resolve_all(&mut self.tctx);
            self.saved_semantics = Some(sem);
        }

        // Resolve inferred `FnSigInfo` return types before exporting to callers.
        let mut own_fns = std::mem::take(&mut self.own_fns);
        for sig in own_fns.values_mut() {
            sig.ret_ty = self.tctx.deep_resolve(&sig.ret_ty);
            sig.param_ty = self.tctx.deep_resolve(&sig.param_ty);
        }
        self.all_functions.extend(functions);

        if self.save_module_snapshots {
            self.module_snapshots.insert(
                mod_path.clone(),
                ModuleScopeSnapshot {
                    type_ns: self.type_ns.clone(),
                    type_aliases: self.type_aliases.clone(),
                    root_scope: self.scopes.first().cloned().unwrap_or_default(),
                    fns: self.fns.clone(),
                    imported_modules: self.imported_modules.clone(),
                    imported_entries: self.imported_entries.clone(),
                },
            );
        }

        ModuleExports {
            types: own_types,
            fns: own_fns,
            queries,
            query_spans,
            modifications,
            mod_spans,
        }
    }

    fn ensure_struct_def(&mut self, id: StructId) {
        if self.structs.contains_key(&id) || !self.resolving_structs.insert(id) {
            return;
        }
        let Some(sd) = self.pending_struct_decls.remove(&id) else {
            self.resolving_structs.remove(&id);
            return;
        };
        let mod_path = self.current_module.clone();
        let cur_mod_opt = mod_opt(&mod_path);
        let saved_tp = std::mem::take(&mut self.current_type_params);
        let saved_tp_spans = std::mem::take(&mut self.type_param_spans);
        let mut tp = HashMap::new();
        let mut tp_names = Vec::new();
        for (i, p) in sd.type_params.iter().enumerate() {
            if tp.insert(p.node.clone(), i as u32).is_some() {
                self.error(p.span, format!("duplicate type parameter `{}`", p.node));
            }
            if let Some(sem) = &mut self.semantics {
                self.type_param_spans.insert(p.node.clone(), p.span);
                sem.record_definition(
                    p.span,
                    Symbol {
                        name: p.node.clone(),
                        kind: SymbolKind::TypeParam,
                        def_span: Some(p.span),
                        owner: None,
                        doc: None,
                        module: cur_mod_opt.clone(),
                    },
                );
            }
            tp_names.push(p.node.clone());
        }
        self.current_type_params = tp;
        let mut seen_fields = HashSet::new();
        let mut fields = Vec::new();
        for f in &sd.fields {
            if !seen_fields.insert(f.name.node.clone()) {
                self.error(
                    f.name.span,
                    format!("duplicate field `{}` in struct `{}`", f.name.node, sd.name.node),
                );
            }
            let ty = self.resolve_type_expr(&f.ty);
            self.struct_field_spans
                .insert((id, f.name.node.clone()), f.name.span);
            if let Some(sem) = &mut self.semantics {
                sem.record_expr_type(f.name.span, ty.clone());
                sem.record_definition(
                    f.name.span,
                    Symbol {
                        name: f.name.node.clone(),
                        kind: SymbolKind::StructField,
                        def_span: Some(f.name.span),
                        owner: Some(sd.name.node.clone()),
                        doc: f.doc.clone(),
                        module: cur_mod_opt.clone(),
                    },
                );
            }
            let core_ty = self.tctx.to_core(&ty).unwrap_or(Type::Unit);
            fields.push(StructFieldDef {
                name: f.name.node.clone(),
                ty: core_ty,
                doc: f.doc.clone(),
            });
        }
        self.current_type_params = saved_tp;
        self.type_param_spans = saved_tp_spans;
        self.structs.insert(
            id,
            StructDef {
                id,
                module: mod_path,
                name: sd.name.node.clone(),
                type_params: tp_names,
                fields,
                doc: sd.doc.clone(),
            },
        );
        self.resolving_structs.remove(&id);
    }

    fn ensure_enum_def(&mut self, id: EnumId) {
        if self.enums.contains_key(&id) || !self.resolving_enums.insert(id) {
            return;
        }
        let Some(ed) = self.pending_enum_decls.remove(&id) else {
            self.resolving_enums.remove(&id);
            return;
        };
        let mod_path = self.current_module.clone();
        let cur_mod_opt = mod_opt(&mod_path);
        let saved_tp = std::mem::take(&mut self.current_type_params);
        let saved_tp_spans = std::mem::take(&mut self.type_param_spans);
        let mut tp = HashMap::new();
        let mut tp_names = Vec::new();
        for (i, p) in ed.type_params.iter().enumerate() {
            if tp.insert(p.node.clone(), i as u32).is_some() {
                self.error(p.span, format!("duplicate type parameter `{}`", p.node));
            }
            if let Some(sem) = &mut self.semantics {
                self.type_param_spans.insert(p.node.clone(), p.span);
                sem.record_definition(
                    p.span,
                    Symbol {
                        name: p.node.clone(),
                        kind: SymbolKind::TypeParam,
                        def_span: Some(p.span),
                        owner: None,
                        doc: None,
                        module: cur_mod_opt.clone(),
                    },
                );
            }
            tp_names.push(p.node.clone());
        }
        self.current_type_params = tp;
        let mut seen_variants = HashSet::new();
        let mut variants = Vec::new();
        for v in &ed.variants {
            if !seen_variants.insert(v.name.node.clone()) {
                self.error(
                    v.name.span,
                    format!("duplicate variant `{}` in enum `{}`", v.name.node, ed.name.node),
                );
            }
            self.enum_variant_spans
                .insert((id, v.name.node.clone()), v.name.span);
            if let Some(sem) = &mut self.semantics {
                sem.record_definition(
                    v.name.span,
                    Symbol {
                        name: v.name.node.clone(),
                        kind: SymbolKind::EnumVariant,
                        def_span: Some(v.name.span),
                        owner: Some(ed.name.node.clone()),
                        doc: v.doc.clone(),
                        module: cur_mod_opt.clone(),
                    },
                );
            }
            let kind = match &v.kind {
                ast::EnumVariantKind::Unit => EnumVariantKind::Unit,
                ast::EnumVariantKind::Tuple(tys) => {
                    let resolved = tys
                        .iter()
                        .map(|t| {
                            let it = self.resolve_type_expr(t);
                            self.tctx.to_core(&it).unwrap_or(Type::Unit)
                        })
                        .collect();
                    EnumVariantKind::Tuple(resolved)
                }
                ast::EnumVariantKind::Struct(sfields) => {
                    let mut seen_sf = HashSet::new();
                    let mut fs = Vec::new();
                    let owner = format!("{}::{}", ed.name.node, v.name.node);
                    for sf in sfields {
                        if !seen_sf.insert(sf.name.node.clone()) {
                            self.error(
                                sf.name.span,
                                format!("duplicate field `{}` in variant `{owner}`", sf.name.node),
                            );
                        }
                        let it = self.resolve_type_expr(&sf.ty);
                        self.enum_variant_field_spans
                            .insert((id, v.name.node.clone(), sf.name.node.clone()), sf.name.span);
                        if let Some(sem) = &mut self.semantics {
                            sem.record_expr_type(sf.name.span, it.clone());
                            sem.record_definition(
                                sf.name.span,
                                Symbol {
                                    name: sf.name.node.clone(),
                                    kind: SymbolKind::StructField,
                                    def_span: Some(sf.name.span),
                                    owner: Some(owner.clone()),
                                    doc: sf.doc.clone(),
                                    module: cur_mod_opt.clone(),
                                },
                            );
                        }
                        fs.push(StructFieldDef {
                            name: sf.name.node.clone(),
                            ty: self.tctx.to_core(&it).unwrap_or(Type::Unit),
                            doc: sf.doc.clone(),
                        });
                    }
                    EnumVariantKind::Struct(fs)
                }
            };
            variants.push(EnumVariantDef {
                name: v.name.node.clone(),
                kind,
                doc: v.doc.clone(),
            });
        }
        self.current_type_params = saved_tp;
        self.type_param_spans = saved_tp_spans;
        self.enums.insert(
            id,
            EnumDef {
                id,
                module: mod_path,
                name: ed.name.node.clone(),
                type_params: tp_names,
                variants,
                doc: ed.doc.clone(),
            },
        );
        self.resolving_enums.remove(&id);
    }

    fn ensure_fn_sig(&mut self, name: &str) {
        if self.fns.contains_key(name) || !self.resolving_fns.insert(name.to_string()) {
            return;
        }
        let Some((id, fd)) = self.pending_fn_decls.remove(name) else {
            self.resolving_fns.remove(name);
            return;
        };
        let cur_mod_opt = mod_opt(&self.current_module);
        let saved_tp = std::mem::take(&mut self.current_type_params);
        let saved_tp_spans = std::mem::take(&mut self.type_param_spans);
        let mut tp = HashMap::new();
        let mut tp_names = Vec::new();
        for (i, p) in fd.type_params.iter().enumerate() {
            if tp.insert(p.node.clone(), i as u32).is_some() {
                self.error(p.span, format!("duplicate type parameter `{}`", p.node));
            }
            if let Some(sem) = &mut self.semantics {
                self.type_param_spans.insert(p.node.clone(), p.span);
                sem.record_definition(
                    p.span,
                    Symbol {
                        name: p.node.clone(),
                        kind: SymbolKind::TypeParam,
                        def_span: Some(p.span),
                        owner: None,
                        doc: None,
                        module: cur_mod_opt.clone(),
                    },
                );
            }
            tp_names.push(p.node.clone());
        }
        self.current_type_params = tp;
        let param_tys: Vec<InfType> = fd
            .params
            .iter()
            .map(|p| self.resolve_type_expr(&p.ty))
            .collect();
        let param_ty = pack_param_types(&param_tys);
        let ret_ty = match &fd.ret_type {
            Some(rt) => self.resolve_type_expr(rt),
            None => self.tctx.fresh_var(),
        };
        self.current_type_params = saved_tp;
        self.type_param_spans = saved_tp_spans;
        let sig = FnSigInfo {
            id,
            name: fd.name.node.clone(),
            type_params: tp_names,
            param_ty,
            ret_ty,
        };
        self.fns.insert(fd.name.node.clone(), sig.clone());
        self.own_fns.insert(fd.name.node.clone(), sig);
        self.resolving_fns.remove(name);
    }

    fn instantiate_fn_sig(&mut self, sig: &FnSigInfo) -> InfType {
        // When calling a same-module generic `fn` whose return type is omitted (`Var`), check its
        // body on demand first so `TypeParam`s are bound and substituted with fresh caller vars.
        if !sig.type_params.is_empty()
            && matches!(self.tctx.resolve(&sig.ret_ty), InfType::Var(_))
            && !self.checking_fns.contains(&sig.id)
            && let Some(fd) = self.pending_fn_bodies.remove(&sig.id)
        {
            let saved_tp = std::mem::take(&mut self.current_type_params);
            let saved_tp_spans = std::mem::take(&mut self.type_param_spans);
            let saved_locals = std::mem::take(&mut self.current_locals);
            let saved_local_types = std::mem::take(&mut self.current_local_types);
            let saved_local_spans = std::mem::take(&mut self.local_spans);
            let saved_mod_rows = std::mem::take(&mut self.local_mod_rows);
            let saved_tables = std::mem::take(&mut self.local_tables);
            let saved_in_query = self.in_query;
            let saved_uses_lock = self.current_query_uses_lock;
            let saved_locked = std::mem::take(&mut self.locked_locals);
            let saved_unlockable = std::mem::take(&mut self.unlockable_locals);
            let saved_ret = self.current_ret_ty.take();
            let saved_loop = self.loop_depth;
            let saved_caps = std::mem::take(&mut self.fn_captures);
            let saved_scopes = if self.scopes.len() > 1 {
                self.scopes.split_off(1)
            } else {
                Vec::new()
            };

            self.checking_fns.insert(sig.id);
            let done = self.check_fn(&fd, sig);
            self.checking_fns.remove(&sig.id);
            self.checked_fns.insert(sig.id, done);

            self.scopes.extend(saved_scopes);
            self.fn_captures = saved_caps;
            self.loop_depth = saved_loop;
            self.current_ret_ty = saved_ret;
            self.unlockable_locals = saved_unlockable;
            self.locked_locals = saved_locked;
            self.current_query_uses_lock = saved_uses_lock;
            self.in_query = saved_in_query;
            self.local_tables = saved_tables;
            self.local_mod_rows = saved_mod_rows;
            self.local_spans = saved_local_spans;
            self.current_local_types = saved_local_types;
            self.current_locals = saved_locals;
            self.type_param_spans = saved_tp_spans;
            self.current_type_params = saved_tp;
        }
        let args: Vec<InfType> = sig
            .type_params
            .iter()
            .map(|_| self.tctx.fresh_var())
            .collect();
        let param = self.tctx.deep_resolve(&sig.param_ty).substitute_params(&args);
        let ret = self.tctx.deep_resolve(&sig.ret_ty).substitute_params(&args);
        InfType::Fn {
            param: Box::new(param),
            ret: Box::new(ret),
        }
    }

    fn apply_import(
        &mut self,
        imp: &ast::ImportDecl,
        is_top_level: bool,
        mut top_values: Option<&mut HashSet<String>>,
    ) {
        match imp {
            ast::ImportDecl::Table { name, span } => {
                if self.catalog.get(&name.node).is_none() {
                    self.error(*span, format!("unknown table `{}` in database catalog", name.node));
                    return;
                }
                let inserted = self
                    .scopes
                    .last_mut()
                    .unwrap()
                    .explicit_tables
                    .insert(name.node.clone());
                if !inserted {
                    self.error(*span, format!("duplicate import of table `{}` in this scope", name.node));
                } else if let Some(tv) = top_values.as_deref_mut()
                    && !tv.insert(name.node.clone())
                {
                    self.error(
                        *span,
                        format!(
                            "duplicate top-level value `{}` (imported table collides with an existing declaration)",
                            name.node
                        ),
                    );
                }
                if let Some(sem) = &mut self.semantics {
                    let doc = self.catalog.get(&name.node).and_then(|t| t.doc.clone());
                    sem.record_resolution(
                        name.span,
                        Symbol {
                            name: name.node.clone(),
                            kind: SymbolKind::Table,
                            def_span: None,
                            owner: None,
                            doc,
                            module: None,
                        },
                    );
                }
                self.scopes
                    .last_mut()
                    .unwrap()
                    .values
                    .insert(name.node.clone(), ValueEntry::Table(name.node.clone()));
            }
            ast::ImportDecl::ModuleOrSymbol { path, alias, span } => {
                if !is_top_level {
                    self.error(
                        *span,
                        "module imports are only allowed at the top level of a file",
                    );
                    return;
                }
                let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
                if self.module_exports.contains_key(&segs) {
                    // Module import: `import a::b [as c];`
                    let local_name = alias
                        .as_ref()
                        .map(|a| a.node.clone())
                        .unwrap_or_else(|| path.last().node.clone());
                    if self
                        .imported_modules
                        .insert(local_name.clone(), segs.clone())
                        .is_some()
                    {
                        self.error(
                            *span,
                            format!("duplicate imported module name `{local_name}`"),
                        );
                        return;
                    }
                    self.record_module_ref(path.span(), &segs);
                    if let Some(a) = alias {
                        self.record_module_ref(a.span, &segs);
                    }
                    self.imported_mod_decls
                        .push((segs, alias.as_ref().map(|a| a.node.clone()), *span));
                    return;
                }
                if segs.len() >= 2 {
                    let parent = segs[..segs.len() - 1].to_vec();
                    let sym_ident = path.last();
                    let sym_name = &sym_ident.node;
                    if let Some(exports) = self.module_exports.get(&parent).cloned() {
                        let prefix_span = path.segments[0]
                            .span
                            .merge(path.segments[path.segments.len() - 2].span);
                        self.record_module_ref(prefix_span, &parent);
                        let local_name = alias
                            .as_ref()
                            .map(|a| a.node.clone())
                            .unwrap_or_else(|| sym_name.clone());
                        if let Some(&entry) = exports.types.get(sym_name) {
                            if self.type_ns.insert(local_name.clone(), entry).is_some() {
                                self.error(
                                    *span,
                                    format!("duplicate type `{local_name}` imported from `{}`", parent.join("::")),
                                );
                            }
                            if let Some(sem) = &mut self.semantics {
                                let sym = match entry {
                                    TypeEntry::Struct(id) => Some(Symbol {
                                        name: self.structs.get(&id).map(|s| s.name.clone()).unwrap_or_else(|| sym_name.clone()),
                                        kind: SymbolKind::Struct,
                                        def_span: self.struct_spans.get(&id).copied(),
                                        owner: None,
                                        doc: self.structs.get(&id).and_then(|s| s.doc.clone()),
                                        module: mod_opt(&parent),
                                    }),
                                    TypeEntry::Enum(id) => Some(Symbol {
                                        name: self.enums.get(&id).map(|e| e.name.clone()).unwrap_or_else(|| sym_name.clone()),
                                        kind: SymbolKind::Enum,
                                        def_span: self.enum_spans.get(&id).copied(),
                                        owner: None,
                                        doc: self.enums.get(&id).and_then(|e| e.doc.clone()),
                                        module: mod_opt(&parent),
                                    }),
                                    TypeEntry::ResolvedAlias(idx) => self.resolved_aliases.get(idx).map(|ra| Symbol {
                                        name: ra.name.clone(),
                                        kind: SymbolKind::TypeAlias,
                                        def_span: Some(ra.span),
                                        owner: None,
                                        doc: ra.doc.clone(),
                                        module: mod_opt(&parent),
                                    }),
                                    TypeEntry::Alias(_) => None,
                                };
                                if let Some(sym) = sym {
                                    sem.record_resolution(sym_ident.span, sym.clone());
                                    if let Some(a) = alias {
                                        sem.record_resolution(a.span, sym);
                                    }
                                }
                            }
                            return;
                        }
                        if let Some(sig) = exports.fns.get(sym_name).cloned() {
                            if let Some(tv) = top_values.as_deref_mut()
                                && !tv.insert(local_name.clone())
                            {
                                self.error(
                                    *span,
                                    format!("duplicate function `{local_name}` imported from `{}`", parent.join("::")),
                                );
                            }
                            if let Some(sem) = &mut self.semantics {
                                let (def_span, doc) = self
                                    .fn_spans
                                    .get(&sig.id)
                                    .cloned()
                                    .map(|(s, d)| (Some(s), d))
                                    .unwrap_or((None, None));
                                let sym = Symbol {
                                    name: sig.name.clone(),
                                    kind: SymbolKind::Function,
                                    def_span,
                                    owner: None,
                                    doc,
                                    module: mod_opt(&parent),
                                };
                                sem.record_resolution(sym_ident.span, sym.clone());
                                if let Some(a) = alias {
                                    sem.record_resolution(a.span, sym);
                                }
                            }
                            self.fns.insert(local_name, sig);
                            return;
                        }
                        if let Some(q) = exports.queries.iter().find(|q| &q.name == sym_name) {
                            if let Some(tv) = top_values.as_deref_mut()
                                && !tv.insert(local_name.clone())
                            {
                                self.error(
                                    *span,
                                    format!(
                                        "duplicate top-level value `{local_name}` imported from `{}`",
                                        parent.join("::")
                                    ),
                                );
                            }
                            if let Some(sem) = &mut self.semantics {
                                let sym = Symbol {
                                    name: sym_name.clone(),
                                    kind: SymbolKind::Query,
                                    def_span: exports.query_spans.get(sym_name).copied(),
                                    owner: None,
                                    doc: q.doc.clone(),
                                    module: mod_opt(&parent),
                                };
                                sem.record_resolution(sym_ident.span, sym.clone());
                                if let Some(a) = alias {
                                    sem.record_resolution(a.span, sym);
                                }
                            }
                            self.imported_entries.push((
                                parent,
                                sym_name.clone(),
                                alias.as_ref().map(|a| a.node.clone()),
                                *span,
                            ));
                            return;
                        }
                        if let Some(m) = exports.modifications.iter().find(|m| &m.name == sym_name) {
                            if let Some(tv) = top_values.as_deref_mut()
                                && !tv.insert(local_name.clone())
                            {
                                self.error(
                                    *span,
                                    format!(
                                        "duplicate top-level value `{local_name}` imported from `{}`",
                                        parent.join("::")
                                    ),
                                );
                            }
                            if let Some(sem) = &mut self.semantics {
                                let sym = Symbol {
                                    name: sym_name.clone(),
                                    kind: SymbolKind::Modify,
                                    def_span: exports.mod_spans.get(sym_name).copied(),
                                    owner: None,
                                    doc: m.doc.clone(),
                                    module: mod_opt(&parent),
                                };
                                sem.record_resolution(sym_ident.span, sym.clone());
                                if let Some(a) = alias {
                                    sem.record_resolution(a.span, sym);
                                }
                            }
                            self.imported_entries.push((
                                parent,
                                sym_name.clone(),
                                alias.as_ref().map(|a| a.node.clone()),
                                *span,
                            ));
                            return;
                        }
                        self.error(
                            sym_ident.span,
                            format!(
                                "module `{}` has no item named `{sym_name}`",
                                parent.join("::")
                            ),
                        );
                        return;
                    }
                }
                // If the module failed to load (missing or cyclic), the loader already reported it.
            }
        }
    }

    fn check_rpc_serializable(&mut self, ty: &InfType, span: Span) {
        let mut visiting = HashSet::new();
        self.check_rpc_serializable_inner(ty, span, &mut visiting);
    }

    fn check_query_return_type(
        &mut self,
        ty: &Type,
        span: Span,
        qname: &str,
        in_rel: bool,
        visiting: &mut HashSet<String>,
    ) {
        match ty {
            Type::Scalar(_) | Type::Unit => {}
            Type::Maybe(inner) => {
                self.check_query_return_type(inner, span, qname, in_rel, visiting);
            }
            Type::List(inner) if !in_rel => {
                self.check_query_return_type(inner, span, qname, false, visiting);
            }
            Type::Tuple(ts) if !in_rel => {
                for t in ts {
                    self.check_query_return_type(t, span, qname, false, visiting);
                }
            }
            Type::Struct { id, args, .. } if !in_rel => {
                for a in args {
                    self.check_query_return_type(a, span, qname, false, visiting);
                }
                if visiting.insert(format!("S:{}", id.0))
                    && let Some(def) = self.structs.get(id).cloned()
                {
                    for f in &def.fields {
                        let ft = f.ty.substitute(args);
                        self.check_query_return_type(&ft, span, qname, false, visiting);
                    }
                }
            }
            Type::Enum { id, args, .. } if !in_rel => {
                for a in args {
                    self.check_query_return_type(a, span, qname, false, visiting);
                }
                if visiting.insert(format!("E:{}", id.0))
                    && let Some(def) = self.enums.get(id).cloned()
                {
                    for v in &def.variants {
                        match &v.kind {
                            EnumVariantKind::Unit => {}
                            EnumVariantKind::Tuple(ts) => {
                                for t in ts {
                                    let ft = t.substitute(args);
                                    self.check_query_return_type(&ft, span, qname, false, visiting);
                                }
                            }
                            EnumVariantKind::Struct(fs) => {
                                for f in fs {
                                    let ft = f.ty.substitute(args);
                                    self.check_query_return_type(&ft, span, qname, false, visiting);
                                }
                            }
                        }
                    }
                }
            }
            Type::Rel(inner) | Type::First(inner) | Type::One(inner) => {
                if in_rel {
                    self.error(
                        span,
                        format!("query `{qname}` cannot nest `{ty}` inside another relation"),
                    );
                    return;
                }
                match inner.as_ref() {
                    Type::Record(r) if !inner.has_type_params() => {
                        for col_ty in r.fields.values() {
                            if !col_ty.is_column_type() {
                                self.error(
                                    span,
                                    format!(
                                        "query `{qname}` relation column must be a scalar or `Maybe<scalar>`, found `{col_ty}`"
                                    ),
                                );
                            }
                        }
                    }
                    _ => {
                        self.error(
                            span,
                            format!(
                                "query `{qname}` relation/row return `{ty}` must contain a concrete record `{{...}}`"
                            ),
                        );
                    }
                }
            }
            other => {
                self.error(
                    span,
                    format!(
                        "query `{qname}` cannot return non-serializable type `{other}`"
                    ),
                );
            }
        }
    }

    fn check_rpc_serializable_inner(
        &mut self,
        ty: &InfType,
        span: Span,
        visiting: &mut HashSet<String>,
    ) {
        let ty = self.tctx.resolve(ty);
        match ty {
            InfType::Error | InfType::Scalar(_) | InfType::Unit | InfType::TypeParam { .. } => {}
            InfType::Maybe(t) | InfType::List(t) => {
                self.check_rpc_serializable_inner(&t, span, visiting);
            }
            InfType::Tuple(ts) => {
                for t in &ts {
                    self.check_rpc_serializable_inner(t, span, visiting);
                }
            }
            InfType::Struct { id, name: _, args } => {
                for a in &args {
                    self.check_rpc_serializable_inner(a, span, visiting);
                }
                if visiting.insert(format!("S:{}", id.0)) {
                    if let Some(def) = self.structs.get(&id).cloned() {
                        for f in &def.fields {
                            let ft = InfType::from_core(&f.ty).substitute_params(&args);
                            self.check_rpc_serializable_inner(&ft, span, visiting);
                        }
                    }
                }
            }
            InfType::Enum { id, name: _, args } => {
                for a in &args {
                    self.check_rpc_serializable_inner(a, span, visiting);
                }
                if visiting.insert(format!("E:{}", id.0)) {
                    if let Some(def) = self.enums.get(&id).cloned() {
                        for v in &def.variants {
                            match &v.kind {
                                EnumVariantKind::Unit => {}
                                EnumVariantKind::Tuple(ts) => {
                                    for t in ts {
                                        let ft = InfType::from_core(t).substitute_params(&args);
                                        self.check_rpc_serializable_inner(&ft, span, visiting);
                                    }
                                }
                                EnumVariantKind::Struct(fs) => {
                                    for f in fs {
                                        let ft = InfType::from_core(&f.ty).substitute_params(&args);
                                        self.check_rpc_serializable_inner(&ft, span, visiting);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            other => {
                self.error(
                    span,
                    format!(
                        "query parameter type `{}` is not allowed (only scalars, `Maybe`, `List`, tuples, `struct`s, and `enum`s are permitted)",
                        self.tctx.fmt(&other)
                    ),
                );
            }
        }
    }

    // ---- Type resolution ----

    fn infer_static_type_expr(&mut self, expr: &ast::Expr) -> InfType {
        // Static evaluation only; snapshot and discard any temporary captures, locals, or lock flags.
        let saved_caps = self.fn_captures.clone();
        let saved_uses_lock = self.current_query_uses_lock;
        let saved_locals_len = self.current_locals.len();
        let (_, ty) = self.check_expr(expr, None);
        self.fn_captures = saved_caps;
        self.current_query_uses_lock = saved_uses_lock;
        self.current_locals.truncate(saved_locals_len);
        self.tctx.deep_resolve(&ty)
    }

    fn suppress_pending_mod_noop_var(&mut self, ty: &InfType, expr_span: Span) {
        // `TypeCtx::unify` short-circuits `InfType::Error` without binding `Var`, so remove
        // matching deferred `mod::noop` checks inside `expr_span` to avoid duplicate diagnostics.
        if let InfType::Mod(inner) = ty
            && let InfType::Var(vid) = self.tctx.resolve(inner)
        {
            self.pending_mod_noop_checks.retain(|(p_inner, p_span)| {
                let in_expr = p_span.start >= expr_span.start && p_span.end <= expr_span.end;
                !in_expr || !matches!(self.tctx.resolve(p_inner), InfType::Var(pid) if pid == vid)
            });
        }
    }

    fn resolve_type_expr(&mut self, te: &ast::TypeExpr) -> InfType {
        match &te.kind {
            ast::TypeExprKind::Unit => InfType::Unit,
            ast::TypeExprKind::Tuple(ts) => {
                InfType::Tuple(ts.iter().map(|t| self.resolve_type_expr(t)).collect())
            }
            ast::TypeExprKind::Rel(inner) => {
                let it = self.resolve_type_expr(inner);
                let r = self.tctx.resolve(&it);
                if !matches!(
                    r,
                    InfType::Record(_)
                        | InfType::TypeParam { .. }
                        | InfType::Var(_)
                        | InfType::Error
                ) {
                    self.error(
                        inner.span,
                        format!("`rel` requires a record row type, found `{}`", self.tctx.fmt(&r)),
                    );
                }
                InfType::rel(it)
            }
            ast::TypeExprKind::Mod(inner) => {
                let it = self.resolve_type_expr(inner);
                InfType::mod_ty(it)
            }
            ast::TypeExprKind::Ptr(inner) => {
                let it = self.resolve_type_expr(inner);
                InfType::Ptr(Box::new(it))
            }
            ast::TypeExprKind::Fn { params, ret } => {
                let ptys: Vec<InfType> = params.iter().map(|p| self.resolve_type_expr(p)).collect();
                let rty = self.resolve_type_expr(ret);
                InfType::Fn {
                    param: Box::new(pack_param_types(&ptys)),
                    ret: Box::new(rty),
                }
            }
            ast::TypeExprKind::Callback { param, ret } => {
                let pty = self.resolve_type_expr(param);
                let rty = self.resolve_type_expr(ret);
                InfType::Callback {
                    param: Box::new(pty),
                    ret: Box::new(rty),
                }
            }
            ast::TypeExprKind::Typeof(expr) => {
                let resolved = self.infer_static_type_expr(expr);
                if self.tctx.to_core(&resolved).is_err() && !matches!(resolved, InfType::Error) {
                    self.error(
                        te.span,
                        format!("cannot determine unambiguous type in `typeof(...)`: `{}`", self.tctx.fmt(&resolved)),
                    );
                    self.suppress_pending_mod_noop_var(&resolved, expr.span);
                    InfType::Error
                } else {
                    resolved
                }
            }
            ast::TypeExprKind::Rowof(expr) => {
                // ASKHUMAN: Should fn/query/modify/lambda return types be able to reference earlier
                // parameters inside `rowof(param)` / `typeof(param)`? Both currently share `typeof`'s
                // existing signature scoping where parameters are only bound inside the body.
                let resolved = self.infer_static_type_expr(expr);
                let inner = match &resolved {
                    InfType::Error => return InfType::Error,
                    InfType::Rel(r) | InfType::First(r) | InfType::One(r) => Some(r.as_ref()),
                    InfType::Mod(m) => match m.as_ref() {
                        InfType::Error => return InfType::Error,
                        InfType::Rel(r) | InfType::First(r) | InfType::One(r) => Some(r.as_ref()),
                        _ => None,
                    },
                    _ => None,
                };
                match inner {
                    Some(r) => {
                        let row = self.tctx.deep_resolve(r);
                        if self.tctx.to_core(&row).is_err() && !matches!(row, InfType::Error) {
                            self.error(
                                te.span,
                                format!(
                                    "cannot determine unambiguous row type in `rowof(...)`: `{}`",
                                    self.tctx.fmt(&row)
                                ),
                            );
                            InfType::Error
                        } else {
                            row
                        }
                    }
                    None => {
                        self.error(
                            te.span,
                            format!(
                                "`rowof(...)` expects an expression of type `rel`, `First`, `One`, `mod rel`, `mod First`, or `mod One`, found `{}`",
                                self.tctx.fmt(&resolved)
                            ),
                        );
                        self.suppress_pending_mod_noop_var(&resolved, expr.span);
                        InfType::Error
                    }
                }
            }
            ast::TypeExprKind::Record(fields) => {
                let mut map = BTreeMap::new();
                for (name, fte) in fields {
                    if map.contains_key(&name.node) {
                        self.error(name.span, format!("duplicate field `{}` in record type", name.node));
                    }
                    let fty = self.resolve_type_expr(fte);
                    self.check_column_type(&fty, fte.span);
                    map.insert(name.node.clone(), fty);
                }
                InfType::Record(map)
            }
            ast::TypeExprKind::RecordUpdate { base, clauses } => {
                let base_ty = self.resolve_type_expr(base);
                let resolved = self.tctx.deep_resolve(&base_ty);
                let base_fields = match resolved {
                    InfType::Record(fs) => fs,
                    InfType::Error => return InfType::Error,
                    other => {
                        self.error(
                            base.span,
                            format!("record type update requires a record type, found `{}`", self.tctx.fmt(&other)),
                        );
                        return InfType::Error;
                    }
                };
                let mut assigns = Vec::new();
                let mut removes = Vec::new();
                let mut renames = Vec::new();
                for c in clauses {
                    match c {
                        ast::RecordTypeClause::Assign { name, ty } => {
                            let fty = self.resolve_type_expr(ty);
                            self.check_column_type(&fty, ty.span);
                            assigns.push((name.clone(), fty));
                        }
                        ast::RecordTypeClause::Remove(name) => removes.push(name.clone()),
                        ast::RecordTypeClause::Rename { from, to } => {
                            renames.push((from.clone(), to.clone()));
                        }
                    }
                }
                let updated = self.apply_record_update(&base_fields, &assigns, &removes, &renames);
                InfType::Record(updated)
            }
            ast::TypeExprKind::Named { path, args } => {
                let name = path.last();
                if path.is_single() {
                    if let Some(&idx) = self.current_type_params.get(&name.node) {
                        if !args.is_empty() {
                            self.error(name.span, format!("type parameter `{}` cannot take type arguments", name.node));
                        }
                        if let Some(sem) = &mut self.semantics {
                            let cur_mod = mod_opt(&self.current_module);
                            sem.record_resolution(
                                name.span,
                                Symbol {
                                    name: name.node.clone(),
                                    kind: SymbolKind::TypeParam,
                                    def_span: self.type_param_spans.get(&name.node).copied(),
                                    owner: None,
                                    doc: None,
                                    module: cur_mod,
                                },
                            );
                        }
                        return InfType::TypeParam {
                            index: idx,
                            name: name.node.clone(),
                        };
                    }
                    if name.node == "Maybe" {
                        if args.len() != 1 {
                            self.error(te.span, format!("`Maybe` expects 1 type argument, found {}", args.len()));
                            return InfType::Error;
                        }
                        let inner = self.resolve_type_expr(&args[0]);
                        return InfType::maybe(inner);
                    }
                    if name.node == "List" {
                        if args.len() != 1 {
                            self.error(te.span, format!("`List` expects 1 type argument, found {}", args.len()));
                            return InfType::Error;
                        }
                        let inner = self.resolve_type_expr(&args[0]);
                        return InfType::list(inner);
                    }
                    if name.node == "First" {
                        if args.len() != 1 {
                            self.error(te.span, format!("`First` expects 1 type argument, found {}", args.len()));
                            return InfType::Error;
                        }
                        let inner = self.resolve_type_expr(&args[0]);
                        return InfType::first(inner);
                    }
                    if name.node == "One" {
                        if args.len() != 1 {
                            self.error(te.span, format!("`One` expects 1 type argument, found {}", args.len()));
                            return InfType::Error;
                        }
                        let inner = self.resolve_type_expr(&args[0]);
                        return InfType::one(inner);
                    }
                }
                if let Some(entry) = self.resolve_type_path(path) {
                    let resolved_args: Vec<InfType> =
                        args.iter().map(|a| self.resolve_type_expr(a)).collect();
                    match entry {
                        TypeEntry::Struct(id) => {
                            let expected = self
                                .struct_arities
                                .get(&id)
                                .copied()
                                .or_else(|| self.structs.get(&id).map(|s| s.type_params.len()));
                            if let Some(expected) = expected
                                && resolved_args.len() != expected
                            {
                                self.error(
                                    te.span,
                                    format!(
                                        "struct `{}` expects {expected} type argument(s), found {}",
                                        name.node,
                                        resolved_args.len()
                                    ),
                                );
                            }
                            let canonical_name = self
                                .structs
                                .get(&id)
                                .map(|s| s.name.clone())
                                .unwrap_or_else(|| name.node.clone());
                            if let Some(sem) = &mut self.semantics {
                                let def_span = self.struct_spans.get(&id).copied();
                                let doc = self.structs.get(&id).and_then(|s| s.doc.clone());
                                let smod = self.struct_modules.get(&id).and_then(|m| mod_opt(m));
                                sem.record_resolution(
                                    name.span,
                                    Symbol {
                                        name: canonical_name.clone(),
                                        kind: SymbolKind::Struct,
                                        def_span,
                                        owner: None,
                                        doc,
                                        module: smod,
                                    },
                                );
                            }
                            return InfType::Struct {
                                id,
                                name: canonical_name,
                                args: resolved_args,
                            };
                        }
                        TypeEntry::Enum(id) => {
                            let expected = self
                                .enum_arities
                                .get(&id)
                                .copied()
                                .or_else(|| self.enums.get(&id).map(|e| e.type_params.len()));
                            if let Some(expected) = expected
                                && resolved_args.len() != expected
                            {
                                self.error(
                                    te.span,
                                    format!(
                                        "enum `{}` expects {expected} type argument(s), found {}",
                                        name.node,
                                        resolved_args.len()
                                    ),
                                );
                            }
                            let canonical_name = self
                                .enums
                                .get(&id)
                                .map(|e| e.name.clone())
                                .unwrap_or_else(|| name.node.clone());
                            if let Some(sem) = &mut self.semantics {
                                let def_span = self.enum_spans.get(&id).copied();
                                let doc = self.enums.get(&id).and_then(|e| e.doc.clone());
                                let emod = self.enum_modules.get(&id).and_then(|m| mod_opt(m));
                                sem.record_resolution(
                                    name.span,
                                    Symbol {
                                        name: canonical_name.clone(),
                                        kind: SymbolKind::Enum,
                                        def_span,
                                        owner: None,
                                        doc,
                                        module: emod,
                                    },
                                );
                            }
                            return InfType::Enum {
                                id,
                                name: canonical_name,
                                args: resolved_args,
                            };
                        }
                        TypeEntry::Alias(idx) => {
                            let ta = self.type_aliases[idx].clone();
                            if resolved_args.len() != ta.type_params.len() {
                                self.error(
                                    te.span,
                                    format!(
                                        "type alias `{}` expects {} type argument(s), found {}",
                                        name.node,
                                        ta.type_params.len(),
                                        resolved_args.len()
                                    ),
                                );
                                return InfType::Error;
                            }
                            if !self.resolving_aliases.insert(ta.name.node.clone()) {
                                self.error(te.span, format!("cyclic type alias `{}`", ta.name.node));
                                return InfType::Error;
                            }
                            let saved_tp = std::mem::take(&mut self.current_type_params);
                            for (i, p) in ta.type_params.iter().enumerate() {
                                self.current_type_params.insert(p.node.clone(), i as u32);
                            }
                            let body_ty = self.resolve_type_expr(&ta.ty);
                            self.current_type_params = saved_tp;
                            self.resolving_aliases.remove(&ta.name.node);
                            if let Some(sem) = &mut self.semantics {
                                let cur_mod = mod_opt(&self.current_module);
                                sem.record_resolution(
                                    name.span,
                                    Symbol {
                                        name: ta.name.node.clone(),
                                        kind: SymbolKind::TypeAlias,
                                        def_span: Some(ta.name.span),
                                        owner: None,
                                        doc: ta.doc.clone(),
                                        module: cur_mod,
                                    },
                                );
                            }
                            return body_ty.substitute_params(&resolved_args);
                        }
                        TypeEntry::ResolvedAlias(idx) => {
                            let ra = self.resolved_aliases[idx].clone();
                            if resolved_args.len() != ra.type_params.len() {
                                self.error(
                                    te.span,
                                    format!(
                                        "type alias `{}` expects {} type argument(s), found {}",
                                        ra.name,
                                        ra.type_params.len(),
                                        resolved_args.len()
                                    ),
                                );
                                return InfType::Error;
                            }
                            if let Some(sem) = &mut self.semantics {
                                sem.record_resolution(
                                    name.span,
                                    Symbol {
                                        name: ra.name.clone(),
                                        kind: SymbolKind::TypeAlias,
                                        def_span: Some(ra.span),
                                        owner: None,
                                        doc: ra.doc.clone(),
                                        module: mod_opt(&ra.module),
                                    },
                                );
                            }
                            return ra.body.substitute_params(&resolved_args);
                        }
                    }
                }
                if path.is_single() && self.dialect.is_scalar(&name.node) {
                    if !args.is_empty() {
                        self.error(te.span, format!("scalar type `{}` cannot take type arguments", name.node));
                    }
                    if let Some(sem) = &mut self.semantics {
                        sem.record_resolution(
                            name.span,
                            Symbol {
                                name: name.node.clone(),
                                kind: SymbolKind::ScalarType,
                                def_span: None,
                                owner: Some(self.dialect.name().to_string()),
                                doc: None,
                                module: None,
                            },
                        );
                    }
                    return InfType::scalar(&name.node);
                }
                self.error(path.span(), format!("unknown type `{}`", path.display()));
                InfType::Error
            }
        }
    }

    fn check_column_type(&mut self, ty: &InfType, span: Span) {
        let r = self.tctx.resolve(ty);
        let inner = match &r {
            InfType::Maybe(i) => self.tctx.resolve(i),
            other => other.clone(),
        };
        if !matches!(inner, InfType::Scalar(_) | InfType::Error | InfType::Var(_)) {
            self.error(
                span,
                format!(
                    "record field must have a scalar or `Maybe<scalar>` column type, found `{}`",
                    self.tctx.fmt(&r)
                ),
            );
        }
    }

    fn apply_record_update(
        &mut self,
        base: &BTreeMap<String, InfType>,
        assigns: &[(Ident, InfType)],
        removes: &[Ident],
        renames: &[(Ident, Ident)],
    ) -> BTreeMap<String, InfType> {
        let mut removed_set = HashSet::new();
        let mut renamed_from = HashSet::new();
        let mut rename_targets: HashMap<String, &Ident> = HashMap::new();
        let mut assign_targets: HashMap<String, &Ident> = HashMap::new();

        for r in removes {
            if !base.contains_key(&r.node) {
                self.error(r.span, format!("cannot remove unknown field `{}`", r.node));
            }
            if !removed_set.insert(r.node.clone()) {
                self.error(r.span, format!("duplicate removal of field `{}`", r.node));
            }
        }
        for (from, to) in renames {
            if !base.contains_key(&from.node) {
                self.error(from.span, format!("cannot rename unknown field `{}`", from.node));
            }
            if removed_set.contains(&from.node) {
                self.error(from.span, format!("field `{}` cannot be both removed and renamed", from.node));
            }
            if !renamed_from.insert(from.node.clone()) {
                self.error(from.span, format!("duplicate rename of field `{}`", from.node));
            }
            if rename_targets.insert(to.node.clone(), to).is_some() {
                self.error(to.span, format!("duplicate target field `{}` in record update", to.node));
            }
        }
        for (name, _) in assigns {
            if rename_targets.contains_key(&name.node)
                || assign_targets.insert(name.node.clone(), name).is_some()
            {
                self.error(name.span, format!("duplicate target field `{}` in record update", name.node));
            }
        }
        for (from, to) in renames {
            if base.contains_key(&to.node)
                && to.node != from.node
                && !removed_set.contains(&to.node)
                && !renamed_from.contains(&to.node)
            {
                self.error(
                    to.span,
                    format!(
                        "renaming `{}` to `{}` would overwrite existing field `{}`; remove or rename `{}` explicitly",
                        from.node, to.node, to.node, to.node
                    ),
                );
            }
        }

        let mut out = BTreeMap::new();
        for (k, v) in base {
            if !removed_set.contains(k)
                && !renamed_from.contains(k)
                && !assign_targets.contains_key(k)
            {
                out.insert(k.clone(), v.clone());
            }
        }
        for (from, to) in renames {
            if let Some(v) = base.get(&from.node) {
                out.insert(to.node.clone(), v.clone());
            }
        }
        for (name, ty) in assigns {
            out.insert(name.node.clone(), ty.clone());
        }
        out
    }

    // ---- Fn & Query checking ----

    fn check_fn(&mut self, fd: &ast::FnDecl, sig: &FnSigInfo) -> (ScriptFn, InfType) {
        self.current_type_params.clear(); self.type_param_spans.clear();
        for (i, name) in sig.type_params.iter().enumerate() {
            self.current_type_params.insert(name.clone(), i as u32);
        }
        self.current_locals.clear();
        self.current_local_types.clear();
        self.local_spans.clear();
        self.local_mod_rows.clear();
        self.locked_locals.clear();
        self.unlockable_locals.clear();
        self.local_tables.clear();
        self.in_query = false;
        self.current_query_uses_lock = false;
        self.current_ret_ty = Some(sig.ret_ty.clone());
        self.loop_depth = 0;
        self.push_scope(true);

        let param_ir = self.bind_fn_params(&fd.params, &sig.param_ty, fd.span);
        let (body_ir, body_ty) = self.check_block(&fd.body, Some(&sig.ret_ty));
        if let Err(msg) = self.tctx.coerce(&body_ty, &sig.ret_ty) {
            self.error(fd.body.span, msg);
        }

        self.pop_scope();
        self.current_type_params.clear(); self.type_param_spans.clear();
        self.current_ret_ty = None;

        let locals = std::mem::take(&mut self.current_locals);
        let param_type = self.encode_type(&sig.param_ty, fd.span);
        let return_type = self.encode_type(&sig.ret_ty, fd.span);
        (
            ScriptFn {
                id: sig.id,
                module: self.current_module.clone(),
                name: fd.name.node.clone(),
                doc: fd.doc.clone(),
                type_params: sig.type_params.clone(),
                param: param_ir,
                param_type,
                return_type,
                body: body_ir,
                locals,
            },
            sig.ret_ty.clone(),
        )
    }

    fn check_query(&mut self, qd: &ast::QueryDecl, sig: &QuerySigInfo) -> (ScriptQuery, InfType) {
        self.current_type_params.clear(); self.type_param_spans.clear();
        for (i, name) in sig.type_params.iter().enumerate() {
            self.current_type_params.insert(name.clone(), i as u32);
        }
        self.current_locals.clear();
        self.current_local_types.clear();
        self.local_spans.clear();
        self.local_mod_rows.clear();
        self.locked_locals.clear();
        self.unlockable_locals.clear();
        self.local_tables.clear();
        self.in_query = false;
        self.current_query_uses_lock = false;
        self.current_ret_ty = Some(sig.ret_ty.clone());
        self.loop_depth = 0;
        self.push_scope(true);

        let param_ir = self.bind_fn_params(&qd.params, &sig.param_ty, qd.span);
        self.in_query = true;
        let (body_ir, body_ty) = self.check_block(&qd.body, Some(&sig.ret_ty));
        if let Err(msg) = self.tctx.coerce(&body_ty, &sig.ret_ty) {
            self.error(qd.body.span, msg);
        }

        self.pop_scope();
        self.in_query = false;
        let uses_row_locking = self.current_query_uses_lock;
        self.current_query_uses_lock = false;
        self.locked_locals.clear();
        self.unlockable_locals.clear();
        self.local_tables.clear();
        self.current_type_params.clear(); self.type_param_spans.clear();
        self.current_ret_ty = None;

        let locals = std::mem::take(&mut self.current_locals);
        let param_type = self.encode_type(&sig.param_ty, qd.span);
        let return_type = self.encode_type(&sig.ret_ty, qd.span);
        let named_params = sig
            .named_params
            .iter()
            .map(|(n, t)| (n.clone(), self.encode_type(t, qd.span)))
            .collect();
        (
            ScriptQuery {
                id: sig.id,
                module: self.current_module.clone(),
                name: qd.name.node.clone(),
                doc: qd.doc.clone(),
                type_params: sig.type_params.clone(),
                named_params,
                param: param_ir,
                param_type,
                return_type,
                body: body_ir,
                locals,
                uses_row_locking,
            },
            sig.ret_ty.clone(),
        )
    }

    fn check_modify(&mut self, md: &ast::ModifyDecl, sig: &ModSigInfo) -> (ScriptMod, InfType) {
        self.current_type_params.clear(); self.type_param_spans.clear();
        for (i, name) in sig.type_params.iter().enumerate() {
            self.current_type_params.insert(name.clone(), i as u32);
        }
        self.current_locals.clear();
        self.current_local_types.clear();
        self.local_spans.clear();
        self.local_mod_rows.clear();
        self.locked_locals.clear();
        self.unlockable_locals.clear();
        self.local_tables.clear();
        self.in_query = false;
        self.current_query_uses_lock = false;
        self.current_ret_ty = Some(sig.ret_ty.clone());
        self.loop_depth = 0;
        self.push_scope(true);

        let param_ir = self.bind_fn_params(&md.params, &sig.param_ty, md.span);
        let (body_ir, body_ty) = self.check_block(&md.body, Some(&sig.ret_ty));
        if let Err(msg) = self.tctx.coerce(&body_ty, &sig.ret_ty) {
            self.error(md.body.span, msg);
        }

        self.pop_scope();
        self.current_type_params.clear(); self.type_param_spans.clear();
        self.current_ret_ty = None;

        let locals = std::mem::take(&mut self.current_locals);
        let param_type = self.encode_type(&sig.param_ty, md.span);
        let return_type = self.encode_type(&sig.ret_ty, md.span);
        let named_params = sig
            .named_params
            .iter()
            .map(|(n, t)| (n.clone(), self.encode_type(t, md.span)))
            .collect();
        (
            ScriptMod {
                id: sig.id,
                module: self.current_module.clone(),
                name: md.name.node.clone(),
                doc: md.doc.clone(),
                type_params: sig.type_params.clone(),
                named_params,
                param: param_ir,
                param_type,
                return_type,
                body: body_ir,
                locals,
            },
            sig.ret_ty.clone(),
        )
    }

    fn bind_fn_params(&mut self, params: &[ast::Param], packed_ty: &InfType, _span: Span) -> PatternIr {
        let mut seen = HashMap::new();
        match params.len() {
            0 => PatternIr::Wildcard,
            1 => {
                let p = &params[0];
                let ir = self.check_pattern(&p.pattern, packed_ty, false, &mut seen, None);
                self.check_irrefutable_pattern(&p.pattern, &ir, packed_ty, "in a parameter");
                self.insert_bindings(seen);
                ir
            }
            _ => {
                let elem_tys = match self.tctx.resolve(packed_ty) {
                    InfType::Tuple(ts) => ts,
                    _ => vec![InfType::Error; params.len()],
                };
                let mut pats = Vec::new();
                for (p, ety) in params.iter().zip(elem_tys.iter()) {
                    let ir = self.check_pattern(&p.pattern, ety, false, &mut seen, None);
                    self.check_irrefutable_pattern(&p.pattern, &ir, ety, "in a parameter");
                    pats.push(ir);
                }
                self.insert_bindings(seen);
                PatternIr::Tuple(pats)
            }
        }
    }

    fn insert_bindings(&mut self, bindings: HashMap<String, (LocalId, InfType)>) {
        let scope = self.scopes.last_mut().unwrap();
        for (name, (id, ty)) in bindings {
            scope.values.insert(name, ValueEntry::Local { id, ty });
        }
    }

    // ---- Scope lookup ----

    fn lookup_value(&self, name: &str) -> Option<(usize, ValueEntry)> {
        for (i, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(entry) = scope.values.get(name) {
                return Some((i, entry.clone()));
            }
        }
        None
    }

    fn is_deferred_var(&mut self, ty: &InfType) -> bool {
        matches!(self.tctx.resolve(ty), InfType::Var(id) if self.deferred_field_vars.contains(&id))
    }

    fn fresh_deferred_var(&mut self) -> InfType {
        let v = self.tctx.fresh_var();
        if let InfType::Var(id) = &v {
            self.deferred_field_vars.insert(*id);
        }
        v
    }

    fn drain_pending_checks(&mut self) {
        // Resolve deferred tuple indexing before deferred record field accesses (e.g. `x.0.id`).
        let pending_tuples = std::mem::take(&mut self.pending_tuple_checks);
        for (tuple_ty, index, ispan, elem_ty) in pending_tuples {
            let resolved = self.tctx.deep_resolve(&tuple_ty);
            match resolved {
                InfType::Tuple(ts) if index < ts.len() => {
                    if let Err(msg) = self.tctx.unify(&elem_ty, &ts[index]) {
                        self.error(ispan, msg);
                    }
                }
                InfType::Tuple(_) => {
                    self.error(
                        ispan,
                        format!(
                            "invalid tuple index {index} on `{}`",
                            self.tctx.fmt(&tuple_ty)
                        ),
                    );
                    let _ = self.tctx.unify(&elem_ty, &InfType::Error);
                }
                InfType::Var(_) => {
                    self.error(
                        ispan,
                        format!(
                            "cannot infer tuple type for index `.{index}`; add a type annotation on the callback parameter"
                        ),
                    );
                    let _ = self.tctx.unify(&elem_ty, &InfType::Error);
                }
                InfType::Error => {
                    let _ = self.tctx.unify(&elem_ty, &InfType::Error);
                }
                _ => {
                    self.error(
                        ispan,
                        "tuple indexing inside a query expression requires a tuple row parameter or captured script tuple",
                    );
                    let _ = self.tctx.unify(&elem_ty, &InfType::Error);
                }
            }
        }

        // Resolve deferred record field accesses now that call sites have unified callback params.
        let pending = std::mem::take(&mut self.pending_field_checks);
        for (row_ty, field, field_ty) in pending {
            let resolved = self.tctx.deep_resolve(&row_ty);
            match resolved {
                InfType::Record(fs) => match fs.get(&field.node) {
                    Some(actual) => {
                        if let Err(msg) = self.tctx.unify(&field_ty, actual) {
                            self.error(field.span, msg);
                        }
                    }
                    None => {
                        self.error(field.span, format!("unknown field `{}` on record", field.node));
                        let _ = self.tctx.unify(&field_ty, &InfType::Error);
                    }
                },
                InfType::Var(_) => {
                    self.error(
                        field.span,
                        format!(
                            "cannot infer record type for field access `.{}`; add a type annotation on the callback parameter",
                            field.node
                        ),
                    );
                    let _ = self.tctx.unify(&field_ty, &InfType::Error);
                }
                InfType::Error => {
                    let _ = self.tctx.unify(&field_ty, &InfType::Error);
                }
                other => {
                    self.error(
                        field.span,
                        format!("field access `.{}` requires a record, found `{}`", field.node, self.tctx.fmt(&other)),
                    );
                    let _ = self.tctx.unify(&field_ty, &InfType::Error);
                }
            }
        }

        // Re-check deferred unary/binary/`in` operator constraints in insertion order,
        // repeating while any deferred field/op variable resolves.
        self.resolving_pending_ops = true;
        let mut remaining_ops = std::mem::take(&mut self.pending_op_checks);
        while !remaining_ops.is_empty() {
            let mut next_ops = Vec::new();
            let mut progressed = false;
            for item in remaining_ops {
                let waiting = match &item {
                    PendingOp::Un { operand, .. } => self.is_deferred_var(operand),
                    PendingOp::Bin { left, right, .. } => {
                        self.is_deferred_var(left) || self.is_deferred_var(right)
                    }
                    PendingOp::In { lhs, elem, .. } => {
                        self.is_deferred_var(lhs) || self.is_deferred_var(elem)
                    }
                    PendingOp::Cast { src, .. } => self.is_deferred_var(src),
                    PendingOp::HostCall { args, .. } => {
                        args.iter().any(|(ty, _)| self.is_deferred_var(ty))
                    }
                };
                if waiting {
                    next_ops.push(item);
                    continue;
                }
                progressed = true;
                self.run_pending_op(item);
            }
            if !progressed {
                for item in next_ops {
                    self.run_pending_op(item);
                }
                break;
            }
            remaining_ops = next_ops;
        }
        self.resolving_pending_ops = false;

        // Re-check deferred equality constraints once all operator and field variables have settled.
        self.resolving_pending_eqs = true;
        let pending_eqs = std::mem::take(&mut self.pending_eq_checks);
        for (op, ty, in_qexpr, span) in pending_eqs {
            self.check_equality_type(op, &ty, in_qexpr, span);
        }
        self.resolving_pending_eqs = false;

        let pending_caps = std::mem::take(&mut self.pending_capture_checks);
        for (ty, span) in pending_caps {
            let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &ty);
            if !matches!(inner, InfType::Scalar(_) | InfType::Var(_) | InfType::Error) {
                self.error(
                    span,
                    format!(
                        "cannot capture value of type `{}` inside a query expression (only scalars and `Maybe<scalar>` may be captured as values)",
                        self.tctx.fmt(&ty)
                    ),
                );
            }
        }

        let pending_bool3 = std::mem::take(&mut self.pending_bool3_checks);
        for (ty, span, prefix) in pending_bool3 {
            let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &ty);
            if !matches!(inner, InfType::Scalar(ref s) if s.as_str() == "bool")
                && !matches!(inner, InfType::Error)
                && self.tctx.unify(&inner, &InfType::bool()).is_err()
            {
                self.error(span, format!("{prefix}, found `{}`", self.tctx.fmt(&ty)));
            }
        }

        self.check_pending_mod_noops();
        self.deferred_field_vars.clear();
    }

    fn run_pending_op(&mut self, item: PendingOp) {
        match item {
            PendingOp::Un {
                op,
                operand,
                ret,
                span,
            } => {
                let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &operand);
                if let Some(ret) = ret {
                    let out = if matches!(inner, InfType::Var(_) | InfType::Error) {
                        InfType::Error
                    } else {
                        self.check_unop(op, &operand, span)
                    };
                    if let Err(msg) = self.tctx.unify(&ret, &out) {
                        self.error(span, msg);
                    }
                } else if !matches!(inner, InfType::Var(_) | InfType::Error) {
                    let _ = self.check_unop(op, &inner, span);
                }
            }
            PendingOp::Bin {
                op,
                left,
                right,
                ret,
                in_qexpr,
                span,
            } => {
                let (_, li) = unwrap_inf_maybe(&mut self.tctx, &left);
                let (_, ri) = unwrap_inf_maybe(&mut self.tctx, &right);
                if let Some(ret) = ret {
                    let out = if matches!(li, InfType::Error) || matches!(ri, InfType::Error) {
                        InfType::Error
                    } else if matches!(li, InfType::Var(_)) && matches!(ri, InfType::Var(_)) {
                        InfType::Error
                    } else {
                        self.check_binop(op, &left, &right, span, in_qexpr)
                    };
                    if let Err(msg) = self.tctx.unify(&ret, &out) {
                        self.error(span, msg);
                    }
                } else if !matches!(li, InfType::Var(_) | InfType::Error)
                    && !matches!(ri, InfType::Var(_) | InfType::Error)
                {
                    let _ = self.check_binop(op, &li, &ri, span, in_qexpr);
                }
            }
            PendingOp::In {
                lhs,
                elem,
                ret,
                span,
            } => {
                let (_, li) = unwrap_inf_maybe(&mut self.tctx, &lhs);
                let (_, ei) = unwrap_inf_maybe(&mut self.tctx, &elem);
                let out = if matches!(li, InfType::Error) || matches!(ei, InfType::Error) {
                    InfType::Error
                } else {
                    self.check_in_types(&lhs, &elem, span)
                };
                if let Err(msg) = self.tctx.unify(&ret, &out) {
                    self.error(span, msg);
                }
            }
            PendingOp::Cast {
                src,
                target,
                ret,
                span,
            } => {
                let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &src);
                let out = if matches!(inner, InfType::Var(_) | InfType::Error) {
                    InfType::Error
                } else {
                    self.finish_cast_type(&src, &target, span)
                };
                if let Err(msg) = self.tctx.unify(&ret, &out) {
                    self.error(span, msg);
                }
            }
            PendingOp::HostCall {
                args,
                params,
                ret_base,
                ret,
                span,
            } => {
                let skip = args.iter().any(|(ty, _)| {
                    let (_, inner) = unwrap_inf_maybe(&mut self.tctx, ty);
                    matches!(inner, InfType::Error) || self.is_deferred_var(&inner)
                });
                let out = if skip {
                    InfType::Error
                } else {
                    self.check_host_call_types(&args, &params, &ret_base, span)
                };
                if let Err(msg) = self.tctx.unify(&ret, &out) {
                    self.error(span, msg);
                }
            }
        }
    }

    fn note_lambda_capture(&mut self, scope_idx: usize, local: LocalId) {
        if self.fn_captures.is_empty() {
            return;
        }
        // Propagate `local` to every enclosing lambda boundary strictly inside `scope_idx`.
        let cap_len = self.fn_captures.len();
        let mut depth_from_inner = 0usize;
        for (i, s) in self.scopes.iter().enumerate().rev() {
            if !s.is_fn_boundary {
                continue;
            }
            if depth_from_inner >= cap_len || i <= scope_idx {
                break;
            }
            let cap_idx = cap_len - 1 - depth_from_inner;
            if !self.fn_captures[cap_idx].contains(&local) {
                self.fn_captures[cap_idx].push(local);
            }
            depth_from_inner += 1;
        }
    }

    // ---- Blocks & Statements ----

    fn check_block(&mut self, block: &ast::Block, expected: Option<&InfType>) -> (BlockIr, InfType) {
        self.push_scope(false);
        let mut stmts = Vec::new();
        for stmt in &block.stmts {
            if let Some(s) = self.check_stmt(stmt) {
                stmts.push(s);
            }
        }
        let (tail, ty) = if let Some(t) = &block.tail {
            let (tir, tty) = self.check_expr(t, expected);
            (Some(Box::new(tir)), tty)
        } else {
            (None, InfType::Unit)
        };
        let block_ty = self.encode_type(&ty, block.span);
        let ir = BlockIr {
            stmts,
            tail,
            ty: block_ty,
        };
        let final_ty = if block_diverges(&ir) {
            self.tctx.fresh_var()
        } else {
            ty
        };
        self.pop_scope();
        (ir, final_ty)
    }

    fn check_stmt(&mut self, stmt: &ast::Stmt) -> Option<StmtIr> {
        match stmt {
            ast::Stmt::Empty(_) => None,
            ast::Stmt::Import(imp) => {
                self.apply_import(imp, false, None);
                None
            }
            ast::Stmt::Seed(seed) => {
                if !self.in_test {
                    self.error(
                        seed.span,
                        "`seed` statements are only allowed inside `suite` `test` blocks",
                    );
                    return None;
                }
                let compiled = self.check_seed_table_block(seed);
                Some(StmtIr::Expr(ExprIr {
                    kind: ExprIrKind::SeedTable {
                        table: compiled.table,
                        rows: compiled.rows,
                    },
                    ty: Type::Unit,
                }))
            }
            ast::Stmt::Let {
                pattern,
                ty,
                value,
                mutable,
                ..
            } => {
                let ann = ty.as_ref().map(|t| self.resolve_type_expr(t));
                let (val_ir, val_ty) = self.check_expr(value, ann.as_ref());
                let bind_ty = if let Some(ann_ty) = ann {
                    if let Err(msg) = self.tctx.coerce(&val_ty, &ann_ty) {
                        self.error(value.span, msg);
                    }
                    ann_ty
                } else {
                    val_ty
                };
                let mut seen = HashMap::new();
                let pat_ir = self.check_pattern(pattern, &bind_ty, *mutable, &mut seen, None);
                self.check_irrefutable_pattern(pattern, &pat_ir, &bind_ty, "here");
                self.record_pattern_rel_state(&pat_ir, &val_ir);
                self.insert_bindings(seen);
                Some(StmtIr::Let {
                    pattern: pat_ir,
                    value: val_ir,
                })
            }
            ast::Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                ..
            } => {
                let ann = ty.as_ref().map(|t| self.resolve_type_expr(t));
                let (val_ir, val_ty) = self.check_expr(value, ann.as_ref());
                let bind_ty = if let Some(ann_ty) = ann {
                    if let Err(msg) = self.tctx.coerce(&val_ty, &ann_ty) {
                        self.error(value.span, msg);
                    }
                    ann_ty
                } else {
                    val_ty
                };
                let resolved_val = self.tctx.resolve(&bind_ty);
                let unwrap_maybe = matches!(resolved_val, InfType::Maybe(_))
                    && !pattern_matches_top_level_unknown_or_wild(pattern);
                let pat_target_ty = match (&resolved_val, unwrap_maybe) {
                    (InfType::Maybe(inner), true) => (**inner).clone(),
                    _ => resolved_val,
                };
                let (else_ir, _) = self.check_block(else_block, None);
                if !block_diverges(&else_ir) {
                    self.error(
                        else_block.span,
                        "`else` block of `let ... else` must diverge (end with `return`, `break`, `continue`, or an exhaustive empty-enum `match`)",
                    );
                }
                let mut seen = HashMap::new();
                let pat_ir = self.check_pattern(pattern, &pat_target_ty, false, &mut seen, None);
                self.insert_bindings(seen);
                Some(StmtIr::LetElse {
                    pattern: pat_ir,
                    value: val_ir,
                    unwrap_maybe,
                    else_block: else_ir,
                })
            }
            ast::Stmt::Assign { target, value, .. } => {
                let Some((lv_ir, cur_ty)) = self.check_lvalue(target, true, false, "assign to") else {
                    return None;
                };
                let (val_ir, val_ty) = self.check_expr(value, Some(&cur_ty));
                if let Err(msg) = self.tctx.coerce(&val_ty, &cur_ty) {
                    self.error(value.span, msg);
                }
                if let LValueIr::Local(id) = &lv_ir {
                    match self.mod_target_row(&val_ir) {
                        Some(row_ty) => {
                            self.local_mod_rows.insert(*id, row_ty);
                        }
                        None => {
                            self.local_mod_rows.remove(id);
                        }
                    }
                    if self.expr_is_locked(&val_ir) {
                        self.locked_locals.insert(*id);
                    } else {
                        self.locked_locals.remove(id);
                    }
                    if let Some(op) = self.unallowed_lock_op(&val_ir) {
                        self.unlockable_locals.insert(*id, op);
                    } else {
                        self.unlockable_locals.remove(id);
                    }
                    if let Some(tbl) = self.expr_table_owner(&val_ir) {
                        self.local_tables.insert(*id, tbl);
                    } else {
                        self.local_tables.remove(id);
                    }
                }
                Some(StmtIr::Assign {
                    target: lv_ir,
                    value: val_ir,
                })
            }
            ast::Stmt::Return { value, span } => {
                let expected = self.current_ret_ty.clone();
                let val_ir = if let Some(v) = value {
                    let (ir, ty) = self.check_expr(v, expected.as_ref());
                    if let Some(exp) = &expected {
                        if let Err(msg) = self.tctx.coerce(&ty, exp) {
                            self.error(v.span, msg);
                        }
                    }
                    Some(ir)
                } else {
                    if let Some(exp) = &expected {
                        if let Err(msg) = self.tctx.coerce(&InfType::Unit, exp) {
                            self.error(*span, msg);
                        }
                    }
                    None
                };
                Some(StmtIr::Return(val_ir))
            }
            ast::Stmt::Break(span) => {
                if self.loop_depth == 0 {
                    self.error(*span, "`break` is only allowed inside a loop");
                }
                Some(StmtIr::Break)
            }
            ast::Stmt::Continue(span) => {
                if self.loop_depth == 0 {
                    self.error(*span, "`continue` is only allowed inside a loop");
                }
                Some(StmtIr::Continue)
            }
            ast::Stmt::Expr { expr, has_semi, .. } => {
                let (ir, ty) = self.check_expr(expr, None);
                if !*has_semi && !expr_diverges(&ir) {
                    let r = self.tctx.resolve(&ty);
                    if !matches!(r, InfType::Unit | InfType::Error | InfType::Var(_)) {
                        self.error(
                            expr.span,
                            format!(
                                "block expression used as statement must evaluate to `()`, found `{}` (add `;` to discard)",
                                self.tctx.fmt(&r)
                            ),
                        );
                    }
                }
                Some(StmtIr::Expr(ir))
            }
        }
    }

    // ---- Pattern checking ----

    fn check_pattern(
        &mut self,
        pat: &Pattern,
        ty: &InfType,
        mutable: bool,
        bindings: &mut HashMap<String, (LocalId, InfType)>,
        reuse_ids: Option<&HashMap<String, (LocalId, InfType)>>,
    ) -> PatternIr {
        let resolved = self.tctx.resolve(ty);
        match &pat.kind {
            PatternKind::Wildcard => PatternIr::Wildcard,
            PatternKind::Binding(ident) => {
                let id = if let Some(prev) = reuse_ids.and_then(|m| m.get(&ident.node)) {
                    if let Some(sem) = &mut self.semantics {
                        let def_span = self.local_spans.get(&prev.0).copied();
                        let cur_mod = mod_opt(&self.current_module);
                        sem.record_resolution(
                            ident.span,
                            Symbol {
                                name: ident.node.clone(),
                                kind: SymbolKind::Local,
                                def_span,
                                owner: None,
                                doc: None,
                                module: cur_mod,
                            },
                        );
                    }
                    prev.0
                } else {
                    self.alloc_local(ident.node.clone(), resolved.clone(), mutable, ident.span)
                };
                if bindings
                    .insert(ident.node.clone(), (id, resolved.clone()))
                    .is_some()
                {
                    self.error(ident.span, format!("duplicate binding `{}` in pattern", ident.node));
                }
                PatternIr::Binding(id)
            }
            PatternKind::Literal(lit) => {
                match lit {
                    Literal::Unknown => {
                        let inner = self.tctx.fresh_var();
                        if let Err(msg) = self.tctx.coerce(&InfType::maybe(inner), &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                    Literal::Unit => {
                        if let Err(msg) = self.tctx.coerce(&InfType::Unit, &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                    Literal::Bool(_) => {
                        if let Err(msg) = self.tctx.coerce(&InfType::bool(), &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                    Literal::Int(_) => {
                        let it = InfType::Scalar(self.dialect.int_literal_type());
                        if let Err(msg) = self.tctx.coerce(&it, &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                    Literal::Float(_) => {
                        let ft = InfType::Scalar(self.dialect.float_literal_type());
                        if let Err(msg) = self.tctx.coerce(&ft, &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                    Literal::String(_) => {
                        let st = InfType::Scalar(self.dialect.string_literal_type());
                        if let Err(msg) = self.tctx.coerce(&st, &resolved) {
                            self.error(pat.span, msg);
                        }
                    }
                }
                PatternIr::Literal(lit.clone())
            }
            PatternKind::Or(alts) => {
                let mut irs = Vec::new();
                let mut first_map: Option<HashMap<String, (LocalId, InfType)>> = None;
                for alt in alts {
                    let mut alt_map = HashMap::new();
                    let ir = self.check_pattern(
                        alt,
                        &resolved,
                        mutable,
                        &mut alt_map,
                        first_map.as_ref().or(reuse_ids),
                    );
                    if let Some(ref fm) = first_map {
                        let fk: HashSet<&String> = fm.keys().collect();
                        let ak: HashSet<&String> = alt_map.keys().collect();
                        if fk != ak {
                            self.error(alt.span, "all alternatives in an `|` pattern must bind the same variables");
                        } else {
                            for (k, (_, ft)) in fm {
                                if let Some((_, at)) = alt_map.get(k) {
                                    if let Err(msg) = self.tctx.unify(ft, at) {
                                        self.error(alt.span, format!("variable `{k}` has incompatible type in `|` pattern: {msg}"));
                                    }
                                }
                            }
                        }
                    } else {
                        first_map = Some(alt_map);
                    }
                    irs.push(ir);
                }
                if let Some(fm) = first_map {
                    for (k, v) in fm {
                        if bindings.insert(k.clone(), v).is_some() {
                            self.error(pat.span, format!("duplicate binding `{k}` in pattern"));
                        }
                    }
                }
                PatternIr::Or(irs)
            }
            PatternKind::Tuple(elems) => {
                let target = match &resolved {
                    InfType::Maybe(inner) => self.tctx.resolve(inner),
                    other => other.clone(),
                };
                let elem_tys = match target {
                    InfType::Tuple(ts) if ts.len() == elems.len() => ts,
                    InfType::Var(_) => {
                        let ts: Vec<InfType> = elems.iter().map(|_| self.tctx.fresh_var()).collect();
                        let _ = self.tctx.unify(&target, &InfType::Tuple(ts.clone()));
                        ts
                    }
                    InfType::Error => vec![InfType::Error; elems.len()],
                    other => {
                        self.error(
                            pat.span,
                            format!(
                                "expected {}-tuple for pattern, found `{}`",
                                elems.len(),
                                self.tctx.fmt(&other)
                            ),
                        );
                        vec![InfType::Error; elems.len()]
                    }
                };
                let mut irs = Vec::new();
                for (e, ety) in elems.iter().zip(elem_tys.iter()) {
                    irs.push(self.check_pattern(e, ety, mutable, bindings, reuse_ids));
                }
                PatternIr::Tuple(irs)
            }
            PatternKind::UnitVariant(path) => {
                if path.segments.len() < 2 {
                    self.error(path.span(), "expected qualified enum variant `Enum::Variant`");
                    return PatternIr::Wildcard;
                }
                let prefix = &path.segments[..path.segments.len() - 1];
                let member = path.last();
                let Some((eid, def, args, enum_span, _is_mat)) =
                    self.resolve_enum_for_pattern(prefix, &resolved, pat.span)
                else {
                    return PatternIr::Wildcard;
                };
                let Some(var) = def.variants.iter().find(|v| v.name == member.node) else {
                    self.error(member.span, format!("unknown variant `{}::{}`", def.name, member.node));
                    return PatternIr::Wildcard;
                };
                let _ = args;
                if !matches!(var.kind, EnumVariantKind::Unit) {
                    self.error(pat.span, format!("variant `{}::{}` is not a unit variant", def.name, member.node));
                }
                self.record_enum_variant_ref(eid, &def, var, enum_span, member.span);
                PatternIr::EnumVariant {
                    enum_id: eid,
                    variant: member.node.clone(),
                    kind: EnumVariantPatternIr::Unit,
                }
            }
            PatternKind::TupleVariant { path, elems } => {
                if path.segments.len() < 2 {
                    self.error(path.span(), "tuple variant pattern must be qualified as `Enum::Variant(...)`");
                    return PatternIr::Wildcard;
                }
                let prefix = &path.segments[..path.segments.len() - 1];
                let member = path.last();
                let Some((eid, def, args, enum_span, is_mat)) =
                    self.resolve_enum_for_pattern(prefix, &resolved, pat.span)
                else {
                    return PatternIr::Wildcard;
                };
                let Some(var) = def.variants.iter().find(|v| v.name == member.node).cloned() else {
                    self.error(member.span, format!("unknown variant `{}::{}`", def.name, member.node));
                    return PatternIr::Wildcard;
                };
                let EnumVariantKind::Tuple(vtys) = var.kind.clone() else {
                    self.error(pat.span, format!("variant `{}::{}` is not a tuple variant", def.name, member.node));
                    return PatternIr::Wildcard;
                };
                self.record_enum_variant_ref(eid, &def, &var, enum_span, member.span);
                if vtys.len() != elems.len() {
                    self.error(
                        pat.span,
                        format!(
                            "variant `{}::{}` has {} field(s), pattern has {}",
                            def.name,
                            member.node,
                            vtys.len(),
                            elems.len()
                        ),
                    );
                }
                let mut irs = Vec::new();
                for (e, vt) in elems.iter().zip(vtys.iter()) {
                    let mut it = InfType::from_core(vt).substitute_params(&args);
                    if is_mat {
                        it = self.materialize_inf_type(it);
                    }
                    irs.push(self.check_pattern(e, &it, mutable, bindings, reuse_ids));
                }
                PatternIr::EnumVariant {
                    enum_id: eid,
                    variant: member.node.clone(),
                    kind: EnumVariantPatternIr::Tuple(irs),
                }
            }
            PatternKind::StructOrVariant { path, fields, rest } => {
                if let Some(entry) = self.resolve_type_path(path)
                    && let Some(sid) = self.expand_type_entry_to_struct(entry)
                {
                    self.ensure_struct_def(sid);
                    let Some(def) = self.structs.get(&sid).cloned() else {
                        self.error(path.span(), format!("cyclic or unresolved struct `{}`", path.display()));
                        return PatternIr::Wildcard;
                    };
                    if let Some(sem) = &mut self.semantics {
                        let smod = self.struct_modules.get(&sid).and_then(|m| mod_opt(m));
                        sem.record_resolution(
                            path.last().span,
                            Symbol {
                                name: def.name.clone(),
                                kind: SymbolKind::Struct,
                                def_span: self.struct_spans.get(&sid).copied(),
                                owner: None,
                                doc: def.doc.clone(),
                                module: smod.clone(),
                            },
                        );
                        for lf in fields {
                            if let Some(sf) = def.fields.iter().find(|f| f.name == lf.name.node) {
                                sem.record_resolution(
                                    lf.name.span,
                                    Symbol {
                                        name: sf.name.clone(),
                                        kind: SymbolKind::StructField,
                                        def_span: self
                                            .struct_field_spans
                                            .get(&(sid, sf.name.clone()))
                                            .copied(),
                                        owner: Some(def.name.clone()),
                                        doc: sf.doc.clone(),
                                        module: smod.clone(),
                                    },
                                );
                            }
                        }
                    }
                    let args: Vec<InfType> = def.type_params.iter().map(|_| self.tctx.fresh_var()).collect();
                    let sty = InfType::Struct {
                        id: sid,
                        name: def.name.clone(),
                        args: args.clone(),
                    };
                    let (target, is_mat) = match &resolved {
                        InfType::Maybe(inner) => match self.tctx.resolve(inner) {
                            InfType::Materialized(m) => (self.tctx.resolve(&m), true),
                            other => (other, false),
                        },
                        InfType::Materialized(m) => (self.tctx.resolve(m), true),
                        other => (other.clone(), false),
                    };
                    if let Err(msg) = self.tctx.unify(&sty, &target) {
                        self.error(pat.span, msg);
                    }
                    let firs = self.check_struct_pattern_fields(
                        &def.name,
                        &def.fields,
                        &args,
                        is_mat,
                        fields,
                        *rest,
                        mutable,
                        bindings,
                        reuse_ids,
                        pat.span,
                    );
                    PatternIr::Struct {
                        struct_id: sid,
                        fields: firs,
                    }
                } else if path.segments.len() >= 2 {
                    let prefix = &path.segments[..path.segments.len() - 1];
                    let member = path.last();
                    let Some((eid, def, args, enum_span, is_mat)) =
                        self.resolve_enum_for_pattern(prefix, &resolved, pat.span)
                    else {
                        return PatternIr::Wildcard;
                    };
                    let Some(var) = def.variants.iter().find(|v| v.name == member.node).cloned() else {
                        self.error(member.span, format!("unknown variant `{}::{}`", def.name, member.node));
                        return PatternIr::Wildcard;
                    };
                    let EnumVariantKind::Struct(vfields) = var.kind.clone() else {
                        self.error(pat.span, format!("variant `{}::{}` is not a struct variant", def.name, member.node));
                        return PatternIr::Wildcard;
                    };
                    self.record_enum_variant_ref(eid, &def, &var, enum_span, member.span);
                    self.record_enum_variant_field_refs(
                        eid,
                        &def.name,
                        &member.node,
                        &vfields,
                        fields.iter().map(|f| &f.name),
                    );
                    let firs = self.check_struct_pattern_fields(
                        &format!("{}::{}", def.name, member.node),
                        &vfields,
                        &args,
                        is_mat,
                        fields,
                        *rest,
                        mutable,
                        bindings,
                        reuse_ids,
                        pat.span,
                    );
                    PatternIr::EnumVariant {
                        enum_id: eid,
                        variant: member.node.clone(),
                        kind: EnumVariantPatternIr::Struct(firs),
                    }
                } else {
                    self.error(path.span(), format!("unknown struct `{}`", path.display()));
                    PatternIr::Wildcard
                }
            }
        }
    }

    fn resolve_enum_for_pattern(
        &mut self,
        prefix: &[Ident],
        scrutinee_ty: &InfType,
        span: Span,
    ) -> Option<(EnumId, EnumDef, Vec<InfType>, Span, bool)> {
        let Some((eid, enum_span)) = self.resolve_enum_prefix(prefix) else {
            let label = prefix
                .iter()
                .map(|s| s.node.as_str())
                .collect::<Vec<_>>()
                .join("::");
            let pspan = prefix.first().unwrap().span.merge(prefix.last().unwrap().span);
            self.error(pspan, format!("unknown enum `{label}`"));
            return None;
        };
        self.ensure_enum_def(eid);
        let Some(def) = self.enums.get(&eid).cloned() else {
            self.error(span, "cyclic or unresolved enum in pattern");
            return None;
        };
        let args: Vec<InfType> = def.type_params.iter().map(|_| self.tctx.fresh_var()).collect();
        let ety = InfType::Enum {
            id: eid,
            name: def.name.clone(),
            args: args.clone(),
        };
        let (target, is_mat) = match scrutinee_ty {
            InfType::Maybe(inner) => match self.tctx.resolve(inner) {
                InfType::Materialized(m) => (self.tctx.resolve(&m), true),
                other => (other, false),
            },
            InfType::Materialized(m) => (self.tctx.resolve(m), true),
            other => (other.clone(), false),
        };
        if let Err(msg) = self.tctx.unify(&ety, &target) {
            self.error(span, msg);
        }
        Some((eid, def, args, enum_span, is_mat))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_struct_pattern_fields(
        &mut self,
        owner: &str,
        def_fields: &[StructFieldDef],
        args: &[InfType],
        materialized: bool,
        fields: &[ast::StructPatternField],
        rest: bool,
        mutable: bool,
        bindings: &mut HashMap<String, (LocalId, InfType)>,
        reuse_ids: Option<&HashMap<String, (LocalId, InfType)>>,
        span: Span,
    ) -> Vec<(String, PatternIr)> {
        let mut seen = HashSet::new();
        let mut irs = Vec::new();
        for f in fields {
            if !seen.insert(f.name.node.clone()) {
                self.error(f.name.span, format!("duplicate field `{}` in `{owner}` pattern", f.name.node));
                continue;
            }
            let Some(sf) = def_fields.iter().find(|sf| sf.name == f.name.node) else {
                self.error(f.name.span, format!("unknown field `{}` on `{owner}`", f.name.node));
                continue;
            };
            let mut fty = InfType::from_core(&sf.ty).substitute_params(args);
            if materialized {
                fty = self.materialize_inf_type(fty);
            }
            let sub_ir = if let Some(sub) = &f.pattern {
                self.check_pattern(sub, &fty, mutable, bindings, reuse_ids)
            } else {
                let synth = Pattern {
                    kind: PatternKind::Binding(f.name.clone()),
                    span: f.name.span,
                };
                self.check_pattern(&synth, &fty, mutable, bindings, reuse_ids)
            };
            irs.push((f.name.node.clone(), sub_ir));
        }
        if !rest {
            for sf in def_fields {
                if !seen.contains(&sf.name) {
                    self.error(
                        span,
                        format!("pattern for `{owner}` misses field `{}` (use `..` to ignore remaining fields)", sf.name),
                    );
                }
            }
        }
        irs
    }

    // ---- Script Expressions ----

    fn make_expr(&mut self, kind: ExprIrKind, ty: InfType, span: Span) -> (ExprIr, InfType) {
        let encoded = self.encode_type(&ty, span);
        if let Some(sem) = &mut self.semantics {
            sem.record_expr_type(span, ty.clone());
        }
        (ExprIr { kind, ty: encoded }, ty)
    }

    fn insert_auto_derefs(
        &mut self,
        mut ir: ExprIr,
        mut ty: InfType,
        span: Span,
    ) -> (ExprIr, InfType) {
        loop {
            let r = self.tctx.resolve(&ty);
            if let InfType::Ptr(inner) = r {
                let inner_ty = (*inner).clone();
                let (next_ir, next_ty) =
                    self.make_expr(ExprIrKind::Deref(Box::new(ir)), inner_ty, span);
                ir = next_ir;
                ty = next_ty;
            } else {
                return (ir, r);
            }
        }
    }

    fn check_lvalue(
        &mut self,
        lv: &ast::LValue,
        require_mutable: bool,
        mark_escaped: bool,
        verb: &str,
    ) -> Option<(LValueIr, InfType)> {
        let (ir, ty) = self.check_lvalue_raw(lv, verb)?;
        if require_mutable || mark_escaped {
            self.enforce_lvalue_root(&ir, require_mutable, mark_escaped, lv.span(), verb);
        }
        Some((ir, ty))
    }

    fn check_lvalue_raw(&mut self, lv: &ast::LValue, verb: &str) -> Option<(LValueIr, InfType)> {
        match lv {
            ast::LValue::Local(ident) => {
                let Some((sidx, entry)) = self.lookup_value(&ident.node) else {
                    self.error(ident.span, format!("unknown variable `{}`", ident.node));
                    return None;
                };
                match entry {
                    ValueEntry::Local { id, ty, .. } => {
                        self.note_lambda_capture(sidx, id);
                        Some((LValueIr::Local(id), ty))
                    }
                    ValueEntry::Table(_) => {
                        self.error(
                            ident.span,
                            format!("cannot {verb} imported table `{}`", ident.node),
                        );
                        None
                    }
                }
            }
            ast::LValue::Deref(inner) => {
                let (iir, ity) = self.check_lvalue_raw(inner, verb)?;
                let r = self.tctx.resolve(&ity);
                let pointee = match r {
                    InfType::Ptr(p) => (*p).clone(),
                    InfType::Var(_) => {
                        let p = self.tctx.fresh_var();
                        let _ = self.tctx.unify(&r, &InfType::Ptr(Box::new(p.clone())));
                        p
                    }
                    InfType::Error => InfType::Error,
                    other => {
                        self.error(
                            lv.span(),
                            format!("cannot dereference non-pointer type `{}`", self.tctx.fmt(&other)),
                        );
                        InfType::Error
                    }
                };
                Some((LValueIr::Deref(Box::new(iir)), pointee))
            }
            ast::LValue::Field { base, field } => {
                let (mut bir, mut bty) = self.check_lvalue_raw(base, verb)?;
                loop {
                    let r = self.tctx.resolve(&bty);
                    if let InfType::Ptr(inner) = r {
                        bir = LValueIr::Deref(Box::new(bir));
                        bty = (*inner).clone();
                    } else {
                        break;
                    }
                }
                let fty = self.resolve_struct_field(&bty, field);
                Some((
                    LValueIr::Field {
                        base: Box::new(bir),
                        field: field.node.clone(),
                    },
                    fty,
                ))
            }
        }
    }

    fn enforce_lvalue_root(
        &mut self,
        ir: &LValueIr,
        require_mutable: bool,
        mark_escaped: bool,
        span: Span,
        verb: &str,
    ) {
        match ir {
            // Crossing a pointer dereference targets a mutable arena cell, not the pointer binding.
            LValueIr::Deref(_) => {}
            LValueIr::Field { base, .. } => {
                self.enforce_lvalue_root(base, require_mutable, mark_escaped, span, verb);
            }
            LValueIr::Local(id) => {
                let idx = id.0 as usize;
                if let Some(loc) = self.current_locals.get_mut(idx) {
                    if mark_escaped {
                        loc.escaped = true;
                    }
                    if require_mutable && !loc.mutable {
                        let name = loc.name.clone();
                        self.error(
                            span,
                            format!("cannot {verb} immutable binding `{name}`; declare with `var`"),
                        );
                    }
                }
            }
        }
    }

    fn resolve_struct_field(&mut self, ty: &InfType, field: &Ident) -> InfType {
        let r = self.tctx.resolve(ty);
        if field.node.is_empty() {
            if let Some(sem) = &mut self.semantics {
                sem.record_dot_completion(field.span, r, false);
            }
            return InfType::Error;
        }
        let (r, is_mat) = match r {
            InfType::Materialized(inner) => (self.tctx.resolve(&inner), true),
            other => (other, false),
        };
        match r {
            InfType::Struct { id, args, name } => {
                self.ensure_struct_def(id);
                if let Some(def) = self.structs.get(&id).cloned() {
                    if let Some(sf) = def.fields.iter().find(|f| f.name == field.node) {
                        let mut fty = InfType::from_core(&sf.ty).substitute_params(&args);
                        if is_mat {
                            fty = self.materialize_inf_type(fty);
                        }
                        if let Some(sem) = &mut self.semantics {
                            let def_span =
                                self.struct_field_spans.get(&(id, sf.name.clone())).copied();
                            let smod = self.struct_modules.get(&id).and_then(|m| mod_opt(m));
                            sem.record_expr_type(field.span, fty.clone());
                            sem.record_resolution(
                                field.span,
                                Symbol {
                                    name: sf.name.clone(),
                                    kind: SymbolKind::StructField,
                                    def_span,
                                    owner: Some(name),
                                    doc: sf.doc.clone(),
                                    module: smod,
                                },
                            );
                        }
                        return fty;
                    }
                }
                self.error(field.span, format!("unknown field `{}` on struct `{name}`", field.node));
                InfType::Error
            }
            InfType::Record(fields) => {
                if let Some(fty) = fields.get(&field.node) {
                    if let Some(sem) = &mut self.semantics {
                        sem.record_expr_type(field.span, fty.clone());
                        sem.record_resolution(
                            field.span,
                            Symbol {
                                name: field.node.clone(),
                                kind: SymbolKind::StructField,
                                def_span: None,
                                owner: None,
                                doc: None,
                                module: None,
                            },
                        );
                    }
                    fty.clone()
                } else {
                    self.error(
                        field.span,
                        format!("unknown field `{}` on record", field.node),
                    );
                    InfType::Error
                }
            }
            InfType::Error => InfType::Error,
            other => {
                self.error(
                    field.span,
                    format!("field access `.{}` requires a struct, found `{}`", field.node, self.tctx.fmt(&other)),
                );
                InfType::Error
            }
        }
    }

    fn check_expr(&mut self, expr: &ast::Expr, expected: Option<&InfType>) -> (ExprIr, InfType) {
        let span = expr.span;
        match &expr.kind {
            ast::ExprKind::Literal(lit) => {
                let ty = match lit {
                    Literal::Unit => InfType::Unit,
                    Literal::Bool(_) => InfType::bool(),
                    Literal::Int(_) => InfType::Scalar(self.dialect.int_literal_type()),
                    Literal::Float(_) => InfType::Scalar(self.dialect.float_literal_type()),
                    Literal::String(_) => InfType::Scalar(self.dialect.string_literal_type()),
                    Literal::Unknown => {
                        let inner = self.tctx.fresh_var();
                        InfType::maybe(inner)
                    }
                };
                self.make_expr(ExprIrKind::Literal(lit.clone()), ty, span)
            }
            ast::ExprKind::ModNoop => {
                let inner = self.tctx.fresh_var();
                self.pending_mod_noop_checks.push((inner.clone(), span));
                self.make_expr(ExprIrKind::ModNoop, InfType::mod_ty(inner), span)
            }
            ast::ExprKind::Path(path) => {
                if !path.is_single() {
                    if path.segments.len() == 2 && path.segments[0].node == "schema" {
                        let table = &path.segments[1];
                        let Some(ts) = self.catalog.get(&table.node) else {
                            self.error(
                                table.span,
                                format!("unknown table `{}` in database catalog", table.node),
                            );
                            return self.make_expr(
                                ExprIrKind::Literal(Literal::Unit),
                                InfType::Error,
                                span,
                            );
                        };
                        let row = ts.record_type();
                        let ty = InfType::rel(InfType::from_core(&Type::Record(row)));
                        if let Some(sem) = &mut self.semantics {
                            sem.record_resolution(
                                table.span,
                                Symbol {
                                    name: table.node.clone(),
                                    kind: SymbolKind::Table,
                                    def_span: None,
                                    owner: None,
                                    doc: ts.doc.clone(),
                                    module: None,
                                },
                            );
                        }
                        return self.make_expr(ExprIrKind::Table(table.node.clone()), ty, span);
                    }
                    let prefix = &path.segments[..path.segments.len() - 1];
                    let member = path.last();
                    if let Some((eid, enum_span)) = self.resolve_enum_prefix(prefix) {
                        self.ensure_enum_def(eid);
                        let Some(def) = self.enums.get(&eid).cloned() else {
                            self.error(path.span(), format!("cyclic or unresolved enum `{}`", path.display()));
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        };
                        let Some(var) = def.variants.iter().find(|v| v.name == member.node).cloned() else {
                            self.error(member.span, format!("unknown variant `{}::{}`", def.name, member.node));
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        };
                        let args: Vec<InfType> = def.type_params.iter().map(|_| self.tctx.fresh_var()).collect();
                        self.record_enum_variant_ref(eid, &def, &var, enum_span, member.span);
                        let raw_ety = InfType::Enum {
                            id: eid,
                            name: def.name.clone(),
                            args: args.clone(),
                        };
                        return match var.kind {
                            EnumVariantKind::Unit => {
                                let is_mat = self.expects_materialized_enum(expected, eid);
                                let ety = if is_mat {
                                    InfType::materialized(raw_ety)
                                } else {
                                    raw_ety
                                };
                                self.make_expr(
                                    ExprIrKind::EnumVariant {
                                        enum_id: eid,
                                        variant: member.node.clone(),
                                        fields: EnumVariantInitIr::Unit,
                                    },
                                    ety,
                                    span,
                                )
                            }
                            EnumVariantKind::Tuple(vtys) => {
                                let is_mat = expected.is_some_and(|e| {
                                    matches!(self.tctx.resolve(e), InfType::Fn { ret, .. } if self.expects_materialized_enum(Some(&ret), eid))
                                });
                                let ptys: Vec<InfType> = vtys
                                    .iter()
                                    .map(|t| {
                                        let it = InfType::from_core(t).substitute_params(&args);
                                        if is_mat {
                                            self.materialize_inf_type(it)
                                        } else {
                                            it
                                        }
                                    })
                                    .collect();
                                let ety = if is_mat {
                                    InfType::materialized(raw_ety)
                                } else {
                                    raw_ety
                                };
                                let fty = InfType::Fn {
                                    param: Box::new(pack_param_types(&ptys)),
                                    ret: Box::new(ety),
                                };
                                self.make_expr(
                                    ExprIrKind::EnumTupleCtor {
                                        enum_id: eid,
                                        variant: member.node.clone(),
                                    },
                                    fty,
                                    span,
                                )
                            }
                            EnumVariantKind::Struct(_) => {
                                self.error(span, format!("struct variant `{}::{}` must be constructed with `{{ ... }}`", def.name, member.node));
                                self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span)
                            }
                        };
                    }
                    if let Some(sig) = self.resolve_fn_path(path) {
                        let ty = self.instantiate_fn_sig(&sig);
                        if let Some(sem) = &mut self.semantics {
                            let (def_span, doc) = self
                                .fn_spans
                                .get(&sig.id)
                                .cloned()
                                .map(|(s, d)| (Some(s), d))
                                .unwrap_or((None, None));
                            let fmod = self.fn_modules.get(&sig.id).and_then(|m| mod_opt(m));
                            sem.record_resolution(
                                member.span,
                                Symbol {
                                    name: sig.name.clone(),
                                    kind: SymbolKind::Function,
                                    def_span,
                                    owner: None,
                                    doc,
                                    module: fmod,
                                },
                            );
                        }
                        return self.make_expr(ExprIrKind::FnRef(sig.id), ty, span);
                    }
                    self.error(path.span(), format!("unknown path `{}`", path.display()));
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                } else {
                    let ident = path.first();
                    let name = &ident.node;
                    if let Some((sidx, entry)) = self.lookup_value(name) {
                        match entry {
                            ValueEntry::Local { id, ty, .. } => {
                                self.note_lambda_capture(sidx, id);
                                if let Some(sem) = &mut self.semantics {
                                    let def_span = self.local_spans.get(&id).copied();
                                    let cur_mod = mod_opt(&self.current_module);
                                    sem.record_resolution(
                                        ident.span,
                                        Symbol {
                                            name: name.clone(),
                                            kind: SymbolKind::Local,
                                            def_span,
                                            owner: None,
                                            doc: None,
                                            module: cur_mod,
                                        },
                                    );
                                }
                                return self.make_expr(ExprIrKind::Local(id), ty, span);
                            }
                            ValueEntry::Table(tname) => {
                                let ts = self.catalog.get(&tname).unwrap();
                                let row = ts.record_type();
                                let ty = InfType::rel(InfType::from_core(&Type::Record(row)));
                                if let Some(sem) = &mut self.semantics {
                                    sem.record_resolution(
                                        ident.span,
                                        Symbol {
                                            name: tname.clone(),
                                            kind: SymbolKind::Table,
                                            def_span: None,
                                            owner: None,
                                            doc: ts.doc.clone(),
                                            module: None,
                                        },
                                    );
                                }
                                return self.make_expr(ExprIrKind::Table(tname), ty, span);
                            }
                        }
                    }
                    if !self.fns.contains_key(name) {
                        self.ensure_fn_sig(name);
                    }
                    if let Some(sig) = self.fns.get(name).cloned() {
                        let ty = self.instantiate_fn_sig(&sig);
                        if let Some(sem) = &mut self.semantics {
                            let (def_span, doc) = self
                                .fn_spans
                                .get(&sig.id)
                                .cloned()
                                .map(|(s, d)| (Some(s), d))
                                .unwrap_or((None, None));
                            let fmod = self.fn_modules.get(&sig.id).and_then(|m| mod_opt(m));
                            sem.record_resolution(
                                ident.span,
                                Symbol {
                                    name: sig.name.clone(),
                                    kind: SymbolKind::Function,
                                    def_span,
                                    owner: None,
                                    doc,
                                    module: fmod,
                                },
                            );
                        }
                        return self.make_expr(ExprIrKind::FnRef(sig.id), ty, span);
                    }
                    if let Some((builtin, ty)) = self.lookup_builtin(name) {
                        if let Some(sem) = &mut self.semantics {
                            sem.record_resolution(
                                ident.span,
                                Symbol {
                                    name: name.clone(),
                                    kind: SymbolKind::Builtin,
                                    def_span: None,
                                    owner: None,
                                    doc: None,
                                    module: None,
                                },
                            );
                        }
                        return self.make_expr(ExprIrKind::Builtin(builtin), ty, span);
                    }
                    self.error(ident.span, format!("unknown identifier `{name}`"));
                    self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span)
                }
            }
            ast::ExprKind::RecordLit(fields) => {
                if !self.in_test {
                    self.error(
                        span,
                        "anonymous record literals are only allowed inside query expressions and `suite` `test` blocks",
                    );
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                let exp_fields = expected.and_then(|e| {
                    let (_, inner) = unwrap_inf_maybe(&mut self.tctx, e);
                    match inner {
                        InfType::Record(fs) => Some(fs),
                        _ => None,
                    }
                });
                let mut map = BTreeMap::new();
                let mut inits = Vec::with_capacity(fields.len());
                for f in fields {
                    let k = &f.name;
                    if map.contains_key(&k.node) {
                        self.error(k.span, format!("duplicate field `{}` in record literal", k.node));
                    }
                    let exp_v = exp_fields.as_ref().and_then(|fs| fs.get(&k.node));
                    let val_expr = match &f.value {
                        Some(v) => v.clone(),
                        None => ast::Expr {
                            kind: ast::ExprKind::Path(ast::TypePath::single(k.clone())),
                            span: k.span,
                        },
                    };
                    let (vir, mut vty) = self.check_expr(&val_expr, exp_v);
                    if let Some(ev) = exp_v
                        && self.tctx.coerce(&vty, ev).is_ok()
                    {
                        vty = ev.clone();
                    }
                    map.insert(k.node.clone(), vty);
                    inits.push((k.node.clone(), vir));
                }
                self.make_expr(ExprIrKind::RecordLit(inits), InfType::Record(map), span)
            }
            ast::ExprKind::StructLit { path, fields } => {
                if let Some(entry) = self.resolve_type_path(path)
                    && let Some(sid) = self.expand_type_entry_to_struct(entry)
                {
                    self.ensure_struct_def(sid);
                    let Some(def) = self.structs.get(&sid).cloned() else {
                        self.error(path.span(), format!("cyclic or unresolved struct `{}`", path.display()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if let Some(sem) = &mut self.semantics {
                        let smod = self.struct_modules.get(&sid).and_then(|m| mod_opt(m));
                        sem.record_resolution(
                            path.last().span,
                            Symbol {
                                name: def.name.clone(),
                                kind: SymbolKind::Struct,
                                def_span: self.struct_spans.get(&sid).copied(),
                                owner: None,
                                doc: def.doc.clone(),
                                module: smod.clone(),
                            },
                        );
                        for lf in fields {
                            if let Some(sf) = def.fields.iter().find(|f| f.name == lf.name.node) {
                                sem.record_resolution(
                                    lf.name.span,
                                    Symbol {
                                        name: sf.name.clone(),
                                        kind: SymbolKind::StructField,
                                        def_span: self
                                            .struct_field_spans
                                            .get(&(sid, sf.name.clone()))
                                            .copied(),
                                        owner: Some(def.name.clone()),
                                        doc: sf.doc.clone(),
                                        module: smod.clone(),
                                    },
                                );
                            }
                        }
                    }
                    let is_mat = self.expects_materialized_struct(expected, sid);
                    let args: Vec<InfType> = def.type_params.iter().map(|_| self.tctx.fresh_var()).collect();
                    let inits = self.check_struct_lit_fields(&def.name, &def.fields, &args, is_mat, fields, span);
                    let raw_sty = InfType::Struct {
                        id: sid,
                        name: def.name.clone(),
                        args,
                    };
                    let sty = if is_mat {
                        InfType::materialized(raw_sty)
                    } else {
                        raw_sty
                    };
                    self.make_expr(
                        ExprIrKind::StructLit {
                            struct_id: sid,
                            fields: inits,
                        },
                        sty,
                        span,
                    )
                } else if path.segments.len() >= 2 {
                    let prefix = &path.segments[..path.segments.len() - 1];
                    let member = path.last();
                    let Some((eid, enum_span)) = self.resolve_enum_prefix(prefix) else {
                        self.error(path.span(), format!("unknown struct or enum `{}`", path.display()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    self.ensure_enum_def(eid);
                    let Some(def) = self.enums.get(&eid).cloned() else {
                        self.error(path.span(), format!("cyclic or unresolved enum `{}`", path.display()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    let Some(var) = def.variants.iter().find(|v| v.name == member.node).cloned() else {
                        self.error(member.span, format!("unknown variant `{}::{}`", def.name, member.node));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    let EnumVariantKind::Struct(vfields) = var.kind.clone() else {
                        self.error(span, format!("variant `{}::{}` is not a struct variant", def.name, member.node));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    self.record_enum_variant_ref(eid, &def, &var, enum_span, member.span);
                    self.record_enum_variant_field_refs(
                        eid,
                        &def.name,
                        &member.node,
                        &vfields,
                        fields.iter().map(|f| &f.name),
                    );
                    let is_mat = self.expects_materialized_enum(expected, eid);
                    let args: Vec<InfType> = def.type_params.iter().map(|_| self.tctx.fresh_var()).collect();
                    let inits = self.check_struct_lit_fields(
                        &format!("{}::{}", def.name, member.node),
                        &vfields,
                        &args,
                        is_mat,
                        fields,
                        span,
                    );
                    let raw_ety = InfType::Enum {
                        id: eid,
                        name: def.name.clone(),
                        args,
                    };
                    let ety = if is_mat {
                        InfType::materialized(raw_ety)
                    } else {
                        raw_ety
                    };
                    self.make_expr(
                        ExprIrKind::EnumVariant {
                            enum_id: eid,
                            variant: member.node.clone(),
                            fields: EnumVariantInitIr::Struct(inits),
                        },
                        ety,
                        span,
                    )
                } else {
                    self.error(path.span(), format!("unknown struct `{}`", path.display()));
                    self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span)
                }
            }
            ast::ExprKind::ListLit(items) => {
                let exp_elem = expected.and_then(|e| match self.tctx.resolve(e) {
                    InfType::List(i) => Some((*i).clone()),
                    InfType::Maybe(m) => match self.tctx.resolve(&m) {
                        InfType::List(i) => Some((*i).clone()),
                        _ => None,
                    },
                    _ => None,
                });
                let mut elem_ty = exp_elem.clone().unwrap_or_else(|| self.tctx.fresh_var());
                let mut irs = Vec::new();
                for it in items {
                    let (ir, ity) = self.check_expr(it, exp_elem.as_ref());
                    match self.tctx.unify_branches(&elem_ty, &ity) {
                        Ok(t) => elem_ty = t,
                        Err(msg) => self.error(it.span, msg),
                    }
                    irs.push(ir);
                }
                self.make_expr(ExprIrKind::ListLit(irs), InfType::list(elem_ty), span)
            }
            ast::ExprKind::TupleLit(items) => {
                let exp_elems = expected.and_then(|e| {
                    let (_, inner) = unwrap_inf_maybe(&mut self.tctx, e);
                    let inner = match inner {
                        InfType::Materialized(m) => self.tctx.resolve(&m),
                        other => other,
                    };
                    match inner {
                        InfType::Tuple(ts) if ts.len() == items.len() => Some(ts),
                        _ => None,
                    }
                });
                let mut irs = Vec::new();
                let mut tys = Vec::new();
                for (i, it) in items.iter().enumerate() {
                    let exp = exp_elems.as_ref().and_then(|ts| ts.get(i));
                    let (ir, ity) = self.check_expr(it, exp);
                    irs.push(ir);
                    tys.push(ity);
                }
                self.make_expr(ExprIrKind::TupleLit(irs), InfType::Tuple(tys), span)
            }
            ast::ExprKind::Ascribe { expr: inner, ty } => {
                let target = self.resolve_type_expr(ty);
                let (ir, ity) = self.check_expr(inner, Some(&target));
                if let Err(msg) = self.tctx.coerce(&ity, &target) {
                    self.error(span, msg);
                }
                self.make_expr(ir.kind, target, span)
            }
            ast::ExprKind::FieldAccess { base, field } => {
                let (bir, bty) = self.check_expr(base, None);
                let (bir, bty) = self.insert_auto_derefs(bir, bty, base.span);
                let fty = self.resolve_struct_field(&bty, field);
                self.make_expr(
                    ExprIrKind::FieldAccess {
                        base: Box::new(bir),
                        field: field.node.clone(),
                    },
                    fty,
                    span,
                )
            }
            ast::ExprKind::TupleAccess {
                base,
                index,
                index_span,
            } => {
                let (bir, bty) = self.check_expr(base, None);
                let (bir, r) = self.insert_auto_derefs(bir, bty, base.span);
                let ety = match r {
                    InfType::Tuple(ts) if *index < ts.len() => ts[*index].clone(),
                    InfType::Tuple(ts) => {
                        self.error(*index_span, format!("tuple index {index} out of bounds for tuple of length {}", ts.len()));
                        InfType::Error
                    }
                    InfType::Error => InfType::Error,
                    other => {
                        self.error(*index_span, format!("tuple indexing requires a tuple, found `{}`", self.tctx.fmt(&other)));
                        InfType::Error
                    }
                };
                self.make_expr(
                    ExprIrKind::TupleAccess {
                        base: Box::new(bir),
                        index: *index,
                    },
                    ety,
                    span,
                )
            }
            ast::ExprKind::AddrOf(inner) => {
                if let Some(lv) = try_ast_lvalue(inner) {
                    if let Some((lv_ir, ty)) =
                        self.check_lvalue(&lv, true, true, "take address of")
                    {
                        self.make_expr(ExprIrKind::AddrOfPlace(lv_ir), InfType::Ptr(Box::new(ty)), span)
                    } else {
                        self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span)
                    }
                } else {
                    let (iir, ity) = self.check_expr(inner, None);
                    self.make_expr(
                        ExprIrKind::AddrOfValue(Box::new(iir)),
                        InfType::Ptr(Box::new(ity)),
                        span,
                    )
                }
            }
            ast::ExprKind::Deref(inner) => {
                let (iir, ity) = self.check_expr(inner, None);
                let r = self.tctx.resolve(&ity);
                let pointee = match r {
                    InfType::Ptr(p) => (*p).clone(),
                    InfType::Var(_) => {
                        let p = self.tctx.fresh_var();
                        let _ = self.tctx.unify(&r, &InfType::Ptr(Box::new(p.clone())));
                        p
                    }
                    InfType::Error => InfType::Error,
                    other => {
                        self.error(
                            span,
                            format!("cannot dereference non-pointer type `{}`", self.tctx.fmt(&other)),
                        );
                        InfType::Error
                    }
                };
                self.make_expr(ExprIrKind::Deref(Box::new(iir)), pointee, span)
            }
            ast::ExprKind::Unary { op, expr: inner } => {
                let (iir, ity) = self.check_expr(inner, None);
                let rty = self.check_unop(*op, &ity, span);
                self.make_expr(
                    ExprIrKind::Unary {
                        op: *op,
                        expr: Box::new(iir),
                    },
                    rty,
                    span,
                )
            }
            ast::ExprKind::Binary { op, left, right } => {
                let (lir, lty) = self.check_expr(left, None);
                let rhs_exp = if self.in_test && op.is_equality() {
                    let resolved = self.tctx.deep_resolve(&lty);
                    inf_type_contains_materialized(&resolved).then_some(resolved)
                } else {
                    None
                };
                let (rir, rty) = self.check_expr(right, rhs_exp.as_ref());
                let out_ty = self.check_binop(*op, &lty, &rty, span, false);
                self.make_expr(
                    ExprIrKind::Binary {
                        op: *op,
                        left: Box::new(lir),
                        right: Box::new(rir),
                    },
                    out_ty,
                    span,
                )
            }
            ast::ExprKind::Call { callee, args } => {
                if let ast::ExprKind::Path(path) = &callee.kind
                    && path.is_single()
                    && path.first().node == "cast"
                {
                    return self.check_cast_expr(&path.first(), args, span);
                }
                if self.in_test
                    && let ast::ExprKind::Path(path) = &callee.kind
                    && let Some(res) = self.try_check_test_call(path, args, span)
                {
                    return res;
                }
                let callee_exp = if self.in_test
                    && let Some(exp) = expected
                {
                    let inner = match self.tctx.resolve(exp) {
                        InfType::Maybe(m) => self.tctx.resolve(&m),
                        other => other,
                    };
                    if matches!(inner, InfType::Materialized(_)) {
                        Some(InfType::Fn {
                            param: Box::new(self.tctx.fresh_var()),
                            ret: Box::new(inner),
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let (cir, cty) = self.check_expr(callee, callee_exp.as_ref());
                let resolved_c = self.tctx.resolve(&cty);
                let (param_ty, ret_ty) = match resolved_c {
                    InfType::Fn { param, ret } => (*param, *ret),
                    InfType::Error => (InfType::Error, InfType::Error),
                    InfType::Var(_) => {
                        let p = self.tctx.fresh_var();
                        let r = self.tctx.fresh_var();
                        let _ = self.tctx.unify(
                            &resolved_c,
                            &InfType::Fn {
                                param: Box::new(p.clone()),
                                ret: Box::new(r.clone()),
                            },
                        );
                        (p, r)
                    }
                    other => {
                        if matches!(cir.kind, ExprIrKind::ModNoop) {
                            self.error(
                                callee.span,
                                "cannot call `mod::noop` (it is a value, not a function)",
                            );
                            if let InfType::Mod(ref inner) = other
                                && matches!(self.tctx.resolve(inner), InfType::Var(_))
                            {
                                let _ = self.tctx.unify(inner, &InfType::Error);
                            }
                        } else {
                            self.error(
                                callee.span,
                                format!("cannot call value of type `{}`", self.tctx.fmt(&other)),
                            );
                        }
                        (InfType::Error, InfType::Error)
                    }
                };
                let (arg_ir, arg_ty) = self.check_call_args(args, &param_ty, span);
                if let Err(msg) = self.tctx.coerce(&arg_ty, &param_ty) {
                    self.error(span, msg);
                }
                self.make_expr(
                    ExprIrKind::Call {
                        callee: Box::new(cir),
                        arg: Box::new(arg_ir),
                    },
                    ret_ty,
                    span,
                )
            }
            ast::ExprKind::ScriptLambda {
                params,
                ret_type,
                body,
            } => {
                let (exp_param, exp_ret) = match expected.map(|e| self.tctx.resolve(e)) {
                    Some(InfType::Fn { param, ret }) => (Some(*param), Some(*ret)),
                    _ => (None, None),
                };
                let mut ptys = Vec::new();
                let exp_elems = exp_param.as_ref().map(|p| unpack_param_types(&self.tctx.resolve(p), params.len()));
                for (i, p) in params.iter().enumerate() {
                    let t = if let Some(ann) = &p.ty {
                        self.resolve_type_expr(ann)
                    } else if let Some(Some(et)) = exp_elems.as_ref().map(|v| v.get(i).cloned()) {
                        et
                    } else {
                        self.tctx.fresh_var()
                    };
                    ptys.push(t);
                }
                let packed_param = pack_param_types(&ptys);
                let ret_ty = if let Some(rt) = ret_type {
                    self.resolve_type_expr(rt)
                } else {
                    exp_ret.unwrap_or_else(|| self.tctx.fresh_var())
                };

                let saved_ret = self.current_ret_ty.replace(ret_ty.clone());
                let saved_loop = self.loop_depth;
                self.loop_depth = 0;
                self.fn_captures.push(Vec::new());
                self.push_scope(true);

                let mut seen = HashMap::new();
                let param_ir = match params.len() {
                    0 => PatternIr::Wildcard,
                    1 => {
                        let ir = self.check_pattern(&params[0].pattern, &ptys[0], false, &mut seen, None);
                        self.check_irrefutable_pattern(&params[0].pattern, &ir, &ptys[0], "in a lambda parameter");
                        ir
                    }
                    _ => {
                        let ps = params
                            .iter()
                            .zip(ptys.iter())
                            .map(|(p, t)| {
                                let ir = self.check_pattern(&p.pattern, t, false, &mut seen, None);
                                self.check_irrefutable_pattern(&p.pattern, &ir, t, "in a lambda parameter");
                                ir
                            })
                            .collect();
                        PatternIr::Tuple(ps)
                    }
                };
                self.insert_bindings(seen);

                let (body_ir, body_ty) = self.check_expr(body, Some(&ret_ty));
                if let Err(msg) = self.tctx.coerce(&body_ty, &ret_ty) {
                    self.error(body.span, msg);
                }

                self.pop_scope();
                let captures = self.fn_captures.pop().unwrap_or_default();
                self.current_ret_ty = saved_ret;
                self.loop_depth = saved_loop;

                let enc_param = self.encode_type(&packed_param, span);
                let fty = InfType::Fn {
                    param: Box::new(packed_param),
                    ret: Box::new(ret_ty),
                };
                self.make_expr(
                    ExprIrKind::Lambda {
                        param: param_ir,
                        param_type: enc_param,
                        body: Box::new(body_ir),
                        captures,
                    },
                    fty,
                    span,
                )
            }
            ast::ExprKind::QueryCallback(cb) => {
                let (exp_param, exp_ret) = match expected.map(|e| self.tctx.resolve(e)) {
                    Some(InfType::Callback { param, ret }) => (Some(*param), Some(*ret)),
                    _ => (None, None),
                };
                let (cb_ir, cb_ty) = self.check_query_callback(cb, exp_param, exp_ret, None);
                self.make_expr(ExprIrKind::QueryCallback(cb_ir), cb_ty, span)
            }
            ast::ExprKind::Block(block) => {
                let (bir, bty) = self.check_block(block, expected);
                self.make_expr(ExprIrKind::Block(bir), bty, span)
            }
            ast::ExprKind::If {
                cond,
                then_block,
                else_expr,
            } => {
                let (cir, cty) = self.check_expr(cond, Some(&InfType::bool()));
                let cr = self.tctx.resolve(&cty);
                if !matches!(cr, InfType::Scalar(ref s) if s.as_str() == "bool")
                    && !matches!(cr, InfType::Error)
                {
                    if let Err(_) = self.tctx.unify(&cr, &InfType::bool()) {
                        self.error(
                            cond.span,
                            format!(
                                "`if` condition in script mode must have plain type `bool`, found `{}`",
                                self.tctx.fmt(&cr)
                            ),
                        );
                    }
                }
                let before_locked = self.locked_locals.clone();
                let before_unlockable = self.unlockable_locals.clone();
                let (tir, tty) = self.check_block(then_block, expected);
                let then_locked = self.locked_locals.clone();
                let then_unlockable = self.unlockable_locals.clone();
                self.locked_locals = before_locked;
                self.unlockable_locals = before_unlockable;
                let (eir, out_ty) = if let Some(el) = else_expr {
                    let (eir, ety) = self.check_expr(el, expected);
                    let unified = match self.tctx.unify_branches(&tty, &ety) {
                        Ok(t) => t,
                        Err(msg) => {
                            self.error(span, msg);
                            InfType::Error
                        }
                    };
                    (Some(Box::new(eir)), unified)
                } else {
                    if !block_diverges(&tir) {
                        if let Err(msg) = self.tctx.coerce(&tty, &InfType::Unit) {
                            self.error(then_block.span, format!("`if` without `else` must evaluate to `()`: {msg}"));
                        }
                    }
                    (None, InfType::Unit)
                };
                self.locked_locals.extend(then_locked);
                for (k, v) in then_unlockable {
                    self.unlockable_locals.entry(k).or_insert(v);
                }
                self.make_expr(
                    ExprIrKind::If {
                        cond: Box::new(cir),
                        then_block: tir,
                        else_expr: eir,
                    },
                    out_ty,
                    span,
                )
            }
            ast::ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_expr,
            } => {
                let (vir, vty) = self.check_expr(value, None);
                let rv = self.tctx.resolve(&vty);
                let unwrap_maybe = matches!(rv, InfType::Maybe(_))
                    && !pattern_matches_top_level_unknown_or_wild(pattern);
                let target_ty = match (&rv, unwrap_maybe) {
                    (InfType::Maybe(inner), true) => (**inner).clone(),
                    _ => rv,
                };
                let before_locked = self.locked_locals.clone();
                let before_unlockable = self.unlockable_locals.clone();
                self.push_scope(false);
                let mut seen = HashMap::new();
                let pat_ir = self.check_pattern(pattern, &target_ty, false, &mut seen, None);
                self.insert_bindings(seen);
                let (tir, tty) = self.check_block(then_block, expected);
                self.pop_scope();
                let then_locked = self.locked_locals.clone();
                let then_unlockable = self.unlockable_locals.clone();
                self.locked_locals = before_locked;
                self.unlockable_locals = before_unlockable;

                let (eir, out_ty) = if let Some(el) = else_expr {
                    let (eir, ety) = self.check_expr(el, expected);
                    let unified = match self.tctx.unify_branches(&tty, &ety) {
                        Ok(t) => t,
                        Err(msg) => {
                            self.error(span, msg);
                            InfType::Error
                        }
                    };
                    (Some(Box::new(eir)), unified)
                } else {
                    if !block_diverges(&tir) {
                        if let Err(msg) = self.tctx.coerce(&tty, &InfType::Unit) {
                            self.error(then_block.span, format!("`if let` without `else` must evaluate to `()`: {msg}"));
                        }
                    }
                    (None, InfType::Unit)
                };
                self.locked_locals.extend(then_locked);
                for (k, v) in then_unlockable {
                    self.unlockable_locals.entry(k).or_insert(v);
                }
                self.make_expr(
                    ExprIrKind::IfLet {
                        pattern: pat_ir,
                        value: Box::new(vir),
                        unwrap_maybe,
                        then_block: tir,
                        else_expr: eir,
                    },
                    out_ty,
                    span,
                )
            }
            ast::ExprKind::Match { scrutinee, arms } => {
                let (sir, sty) = self.check_expr(scrutinee, None);
                let resolved_s = self.tctx.resolve(&sty);
                let mut arm_irs = Vec::new();
                let mut out_ty = expected.cloned().unwrap_or_else(|| self.tctx.fresh_var());
                let mut unknown_covered = false;
                let mut unguarded_pats = Vec::new();

                let before_locked = self.locked_locals.clone();
                let before_unlockable = self.unlockable_locals.clone();
                let mut merged_locked = HashSet::new();
                let mut merged_unlockable = HashMap::new();
                for arm in arms {
                    self.locked_locals = before_locked.clone();
                    self.unlockable_locals = before_unlockable.clone();
                    self.push_scope(false);
                    let mut seen = HashMap::new();
                    // Narrow top-level IDENT to `T` when scrutinee is `Maybe<T>` and an earlier unguarded arm covered `unknown`.
                    let pat_ty = match (&resolved_s, unknown_covered, &arm.pattern.kind) {
                        (InfType::Maybe(inner), true, PatternKind::Binding(_)) => (**inner).clone(),
                        _ => resolved_s.clone(),
                    };
                    let pat_ir = self.check_pattern(&arm.pattern, &pat_ty, false, &mut seen, None);
                    self.insert_bindings(seen);

                    let guard_ir = if let Some(g) = &arm.guard {
                        let (gir, gty) = self.check_expr(g, Some(&InfType::bool()));
                        let gr = self.tctx.resolve(&gty);
                        if !matches!(gr, InfType::Scalar(ref s) if s.as_str() == "bool")
                            && !matches!(gr, InfType::Error)
                            && self.tctx.unify(&gr, &InfType::bool()).is_err()
                        {
                            self.error(
                                g.span,
                                format!(
                                    "match guard must have plain type `bool`, found `{}`",
                                    self.tctx.fmt(&gr)
                                ),
                            );
                        }
                        Some(gir)
                    } else {
                        None
                    };

                    let (bir, bty) = self.check_expr(&arm.body, expected);
                    match self.tctx.unify_branches(&out_ty, &bty) {
                        Ok(t) => out_ty = t,
                        Err(msg) => self.error(arm.body.span, msg),
                    }
                    self.pop_scope();

                    if arm.guard.is_none() {
                        unguarded_pats.push(&arm.pattern);
                        if pattern_covers_top_level_unknown(&arm.pattern) {
                            unknown_covered = true;
                        }
                    }

                    arm_irs.push(MatchArmIr {
                        pattern: pat_ir,
                        guard: guard_ir,
                        body: bir,
                    });
                    merged_locked.extend(self.locked_locals.iter().copied());
                    for (k, v) in &self.unlockable_locals {
                        merged_unlockable.entry(*k).or_insert(*v);
                    }
                }
                if arms.is_empty() {
                    self.locked_locals = before_locked;
                    self.unlockable_locals = before_unlockable;
                } else {
                    self.locked_locals = merged_locked;
                    self.unlockable_locals = merged_unlockable;
                }

                if !matches!(self.tctx.resolve(&sty), InfType::Error)
                    && !is_exhaustive(&sty, &unguarded_pats, &self.structs, &self.enums, &mut self.tctx)
                {
                    self.error(
                        span,
                        format!(
                            "non-exhaustive `match` on type `{}` (note: guarded arms do not count toward exhaustiveness)",
                            self.tctx.fmt(&sty)
                        ),
                    );
                }

                self.make_expr(
                    ExprIrKind::Match {
                        scrutinee: Box::new(sir),
                        arms: arm_irs,
                    },
                    out_ty,
                    span,
                )
            }
            ast::ExprKind::While { cond, body } => {
                let (cir, cty) = self.check_expr(cond, Some(&InfType::bool()));
                let cr = self.tctx.resolve(&cty);
                if !matches!(cr, InfType::Scalar(ref s) if s.as_str() == "bool")
                    && !matches!(cr, InfType::Error)
                    && self.tctx.unify(&cr, &InfType::bool()).is_err()
                {
                    self.error(
                        cond.span,
                        format!(
                            "`while` condition must have plain type `bool`, found `{}`",
                            self.tctx.fmt(&cr)
                        ),
                    );
                }
                self.loop_depth += 1;
                let (bir, _) = self.check_block(body, None);
                self.loop_depth -= 1;
                self.make_expr(
                    ExprIrKind::While {
                        cond: Box::new(cir),
                        body: bir,
                    },
                    InfType::Unit,
                    span,
                )
            }
            ast::ExprKind::For { pattern, iter, body } => {
                let (iir, ity) = self.check_expr(iter, None);
                let ri = self.tctx.resolve(&ity);
                let elem_ty = match ri {
                    InfType::List(t) => (*t).clone(),
                    InfType::Error => InfType::Error,
                    InfType::Var(_) => {
                        let e = self.tctx.fresh_var();
                        let _ = self.tctx.unify(&ri, &InfType::list(e.clone()));
                        e
                    }
                    other => {
                        self.error(
                            iter.span,
                            format!("`for` loop requires a `List<T>`, found `{}`", self.tctx.fmt(&other)),
                        );
                        InfType::Error
                    }
                };
                self.push_scope(false);
                let mut seen = HashMap::new();
                let pat_ir = self.check_pattern(pattern, &elem_ty, false, &mut seen, None);
                self.check_irrefutable_pattern(pattern, &pat_ir, &elem_ty, "in a `for` loop");
                self.insert_bindings(seen);
                self.loop_depth += 1;
                let (bir, _) = self.check_block(body, None);
                self.loop_depth -= 1;
                self.pop_scope();
                self.make_expr(
                    ExprIrKind::For {
                        pattern: pat_ir,
                        iter: Box::new(iir),
                        body: bir,
                    },
                    InfType::Unit,
                    span,
                )
            }
            ast::ExprKind::RelOp { base, op } => self.check_rel_op(base, op, span),
        }
    }

    fn check_struct_lit_fields(
        &mut self,
        owner: &str,
        def_fields: &[StructFieldDef],
        args: &[InfType],
        materialized: bool,
        fields: &[ast::StructLitField],
        span: Span,
    ) -> Vec<(String, ExprIr)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for f in fields {
            if !seen.insert(f.name.node.clone()) {
                self.error(f.name.span, format!("duplicate field `{}` in `{owner}`", f.name.node));
                continue;
            }
            let Some(sf) = def_fields.iter().find(|sf| sf.name == f.name.node) else {
                self.error(f.name.span, format!("unknown field `{}` on `{owner}`", f.name.node));
                continue;
            };
            let mut expected = InfType::from_core(&sf.ty).substitute_params(args);
            if materialized {
                expected = self.materialize_inf_type(expected);
            }
            let val_expr = match &f.value {
                Some(v) => v.clone(),
                None => ast::Expr {
                    kind: ast::ExprKind::Path(ast::TypePath::single(f.name.clone())),
                    span: f.name.span,
                },
            };
            let (vir, vty) = self.check_expr(&val_expr, Some(&expected));
            if let Err(msg) = self.tctx.coerce(&vty, &expected) {
                self.error(val_expr.span, msg);
            }
            out.push((f.name.node.clone(), vir));
        }
        for sf in def_fields {
            if !seen.contains(&sf.name) {
                self.error(span, format!("missing field `{}` in `{owner}` literal", sf.name));
            }
        }
        out
    }

    fn check_call_args(&mut self, args: &[ast::Expr], expected_param: &InfType, span: Span) -> (ExprIr, InfType) {
        let resolved_exp = self.tctx.resolve(expected_param);
        match args.len() {
            0 => self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Unit, span),
            1 => self.check_expr(&args[0], Some(&resolved_exp)),
            n => {
                let exp_elems = match &resolved_exp {
                    InfType::Tuple(ts) if ts.len() == n => Some(ts.clone()),
                    _ => None,
                };
                let mut irs = Vec::new();
                let mut tys = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    let exp = exp_elems.as_ref().and_then(|v| v.get(i));
                    let (ir, ty) = self.check_expr(a, exp);
                    irs.push(ir);
                    tys.push(ty);
                }
                self.make_expr(ExprIrKind::TupleLit(irs), InfType::Tuple(tys), span)
            }
        }
    }

    fn resolve_cast_target(&mut self, path: &ast::TypePath, span: Span) -> Option<ScalarType> {
        if matches!(
            self.resolve_type_path(path),
            Some(TypeEntry::Alias(_) | TypeEntry::ResolvedAlias(_))
        ) {
            let te = ast::TypeExpr {
                kind: ast::TypeExprKind::Named {
                    path: path.clone(),
                    args: Vec::new(),
                },
                span,
            };
            let resolved = self.resolve_type_expr(&te);
            match self.tctx.deep_resolve(&resolved) {
                InfType::Scalar(s) => return Some(s),
                InfType::Error => return None,
                other => {
                    self.error(
                        span,
                        format!(
                            "`cast` target `{}` resolves to `{}`, which is not a scalar type in dialect `{}`",
                            path.display(),
                            self.tctx.fmt(&other),
                            self.dialect.name()
                        ),
                    );
                    return None;
                }
            }
        }
        if path.is_single() {
            let ident = path.first();
            let name = ident.node.as_str();
            if self.dialect.is_scalar(name) {
                if let Some(sem) = &mut self.semantics {
                    sem.record_resolution(
                        ident.span,
                        Symbol {
                            name: ident.node.clone(),
                            kind: SymbolKind::ScalarType,
                            def_span: None,
                            owner: None,
                            doc: None,
                            module: None,
                        },
                    );
                }
                return Some(ScalarType::new(name));
            }
        }
        self.error(
            span,
            format!(
                "`cast` target `{}` is not a scalar type in dialect `{}`",
                path.display(),
                self.dialect.name()
            ),
        );
        None
    }

    fn finish_cast_type(
        &mut self,
        src_ty: &InfType,
        target: &ScalarType,
        span: Span,
    ) -> InfType {
        let r = self.tctx.resolve(src_ty);
        if !self.resolving_pending_ops && self.is_deferred_var(&r) {
            let ret = self.fresh_deferred_var();
            self.pending_op_checks.push(PendingOp::Cast {
                src: r,
                target: target.clone(),
                ret: ret.clone(),
                span,
            });
            return ret;
        }
        let (is_maybe, inner) = unwrap_inf_maybe(&mut self.tctx, &r);
        let resolved = self.tctx.resolve(&inner);
        match resolved {
            InfType::Scalar(from) => {
                if !self.dialect.can_cast(&from, target) {
                    self.error(
                        span,
                        format!(
                            "cannot cast `{from}` to `{target}` in dialect `{}`",
                            self.dialect.name()
                        ),
                    );
                }
            }
            InfType::Error | InfType::Var(_) => {}
            other => {
                self.error(
                    span,
                    format!("`cast` expects a scalar value, found `{}`", self.tctx.fmt(&other)),
                );
            }
        }
        if is_maybe {
            InfType::maybe(InfType::Scalar(target.clone()))
        } else {
            InfType::Scalar(target.clone())
        }
    }

    fn record_cast_builtin(&mut self, callee_ident: &Ident) {
        if let Some(sem) = &mut self.semantics {
            sem.record_resolution(
                callee_ident.span,
                Symbol {
                    name: callee_ident.node.clone(),
                    kind: SymbolKind::Builtin,
                    def_span: None,
                    owner: None,
                    doc: None,
                    module: None,
                },
            );
        }
    }

    fn check_cast_expr(
        &mut self,
        callee_ident: &Ident,
        args: &[ast::Expr],
        span: Span,
    ) -> (ExprIr, InfType) {
        self.record_cast_builtin(callee_ident);
        if args.len() != 2 {
            self.error(
                span,
                format!("`cast` expects 2 arguments `cast(expr, type)`, found {}", args.len()),
            );
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        }
        let target_path = match &args[1].kind {
            ast::ExprKind::Path(p) => p,
            _ => {
                self.error(
                    args[1].span,
                    "`cast` second argument must be a scalar type name (e.g. `cast(x, uuid)`)",
                );
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
        };
        let (val_ir, val_ty) = self.check_expr(&args[0], None);
        let Some(target) = self.resolve_cast_target(target_path, args[1].span) else {
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        };
        let out_ty = self.finish_cast_type(&val_ty, &target, span);
        self.make_expr(
            ExprIrKind::Cast {
                expr: Box::new(val_ir),
                target,
            },
            out_ty,
            span,
        )
    }

    fn check_cast_qexpr(
        &mut self,
        callee_ident: &Ident,
        args: &[QExpr],
        qctx: &mut QueryCtx,
        span: Span,
    ) -> (ScalarIr, InfType) {
        self.record_cast_builtin(callee_ident);
        if args.len() != 2 {
            self.error(
                span,
                format!("`cast` expects 2 arguments `cast(expr, type)`, found {}", args.len()),
            );
            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
        }
        let target_path = match &args[1].kind {
            QExprKind::Ident(ident) => ast::TypePath::single(ident.clone()),
            _ => {
                self.error(
                    args[1].span,
                    "`cast` second argument must be a scalar type name (e.g. `cast(x, uuid)`)",
                );
                return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
        };
        let (val_ir, val_ty) = self.check_qexpr(&args[0], qctx, None);
        let Some(target) = self.resolve_cast_target(&target_path, args[1].span) else {
            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
        };
        let out_ty = self.finish_cast_type(&val_ty, &target, span);
        self.make_scalar(
            ScalarIrKind::Cast {
                expr: Box::new(val_ir),
                target,
            },
            out_ty,
            span,
        )
    }

    fn lookup_builtin(&mut self, name: &str) -> Option<(BuiltinFn, InfType)> {
        let t = self.tctx.fresh_var();
        match name {
            "is_unknown" => Some((
                BuiltinFn::IsUnknown,
                InfType::Fn {
                    param: Box::new(InfType::maybe(t)),
                    ret: Box::new(InfType::bool()),
                },
            )),
            "len" => Some((
                BuiltinFn::Len,
                InfType::Fn {
                    param: Box::new(InfType::list(t)),
                    ret: Box::new(InfType::int()),
                },
            )),
            "is_empty" => Some((
                BuiltinFn::IsEmpty,
                InfType::Fn {
                    param: Box::new(InfType::list(t)),
                    ret: Box::new(InfType::bool()),
                },
            )),
            "append" => Some((
                BuiltinFn::Append,
                InfType::Fn {
                    param: Box::new(InfType::Tuple(vec![InfType::list(t.clone()), t.clone()])),
                    ret: Box::new(InfType::list(t)),
                },
            )),
            "concat" => Some((
                BuiltinFn::Concat,
                InfType::Fn {
                    param: Box::new(InfType::Tuple(vec![
                        InfType::list(t.clone()),
                        InfType::list(t.clone()),
                    ])),
                    ret: Box::new(InfType::list(t)),
                },
            )),
            _ => None,
        }
    }

    // ---- Operators (shared between script and query phases) ----

    fn check_unop(&mut self, op: UnOp, ty: &InfType, span: Span) -> InfType {
        let r = self.tctx.resolve(ty);
        if !self.resolving_pending_ops && self.is_deferred_var(&r) {
            let ret = self.fresh_deferred_var();
            self.pending_op_checks.push(PendingOp::Un {
                op,
                operand: r,
                ret: Some(ret.clone()),
                span,
            });
            return ret;
        }
        let (is_maybe, inner) = match r {
            InfType::Maybe(i) => (true, self.tctx.resolve(&i)),
            other => (false, other),
        };
        let base_ret = match (op, &inner) {
            (_, InfType::Error) => return InfType::Error,
            (UnOp::Not, InfType::Scalar(s)) if s.as_str() == "bool" => InfType::bool(),
            (UnOp::Not, InfType::Var(_)) => {
                let _ = self.tctx.unify(&inner, &InfType::bool());
                InfType::bool()
            }
            (UnOp::Neg, InfType::Scalar(s)) => match self.dialect.unop_type(UnOp::Neg, s) {
                Some(rt) => InfType::Scalar(rt),
                None => {
                    self.error(span, format!("unary `-` is not supported on type `{s}`"));
                    return InfType::Error;
                }
            },
            (UnOp::Neg, InfType::Var(_)) => {
                if !self.resolving_pending_ops {
                    self.pending_op_checks.push(PendingOp::Un {
                        op,
                        operand: inner.clone(),
                        ret: None,
                        span,
                    });
                }
                inner.clone()
            }
            _ => {
                self.error(span, format!("unary `{op}` cannot be applied to `{}`", self.tctx.fmt(&inner)));
                return InfType::Error;
            }
        };
        if is_maybe {
            InfType::maybe(base_ret)
        } else {
            base_ret
        }
    }

    fn check_binop(
        &mut self,
        op: BinOp,
        left: &InfType,
        right: &InfType,
        span: Span,
        in_qexpr: bool,
    ) -> InfType {
        let l = self.tctx.resolve(left);
        let r = self.tctx.resolve(right);
        if matches!(l, InfType::Error) || matches!(r, InfType::Error) {
            return InfType::Error;
        }
        if !self.resolving_pending_ops
            && op != BinOp::In
            && (self.is_deferred_var(&l) || self.is_deferred_var(&r))
        {
            let ret = self.fresh_deferred_var();
            self.pending_op_checks.push(PendingOp::Bin {
                op,
                left: l,
                right: r,
                ret: Some(ret.clone()),
                in_qexpr,
                span,
            });
            return ret;
        }
        if op == BinOp::Coalesce {
            return match (&l, &r) {
                (InfType::Maybe(li), InfType::Maybe(ri)) => match self.tctx.unify_branches(li, ri) {
                    Ok(t) => InfType::maybe(t),
                    Err(msg) => {
                        self.error(span, msg);
                        InfType::Error
                    }
                },
                (InfType::Maybe(li), other) => match self.tctx.unify(li, other) {
                    Ok(()) => self.tctx.resolve(other),
                    Err(msg) => {
                        self.error(span, msg);
                        InfType::Error
                    }
                },
                (other, InfType::Maybe(ri)) => match self.tctx.unify(other, ri) {
                    Ok(()) => self.tctx.resolve(other),
                    Err(msg) => {
                        self.error(span, msg);
                        InfType::Error
                    }
                },
                _ => match self.tctx.unify(&l, &r) {
                    Ok(()) => self.tctx.resolve(&l),
                    Err(msg) => {
                        self.error(span, msg);
                        InfType::Error
                    }
                },
            };
        }
        if op == BinOp::In {
            let elem = match &r {
                InfType::List(e) => self.tctx.resolve(e),
                other => {
                    self.error(span, format!("right-hand side of `in` must be a `List<T>`, found `{}`", self.tctx.fmt(other)));
                    return InfType::Error;
                }
            };
            return self.check_in_types(&l, &elem, span);
        }

        let (lm, li) = unwrap_inf_maybe(&mut self.tctx, &l);
        let (rm, ri) = unwrap_inf_maybe(&mut self.tctx, &r);
        let any_maybe = lm || rm;

        let base_ret = if op.is_logical() {
            if self.tctx.unify(&li, &InfType::bool()).is_err() {
                self.error(span, format!("operator `{op}` requires `bool` operands, found `{}`", self.tctx.fmt(&li)));
                return InfType::Error;
            }
            if self.tctx.unify(&ri, &InfType::bool()).is_err() {
                self.error(span, format!("operator `{op}` requires `bool` operands, found `{}`", self.tctx.fmt(&ri)));
                return InfType::Error;
            }
            InfType::bool()
        } else if op.is_comparison() {
            if self.tctx.unify(&li, &ri).is_err() {
                self.error(
                    span,
                    format!(
                        "cannot compare `{}` and `{}` with `{op}`",
                        self.tctx.fmt(&li),
                        self.tctx.fmt(&ri)
                    ),
                );
                return InfType::Error;
            }
            if op.is_equality() {
                self.check_equality_type(op, &li, in_qexpr, span);
            } else {
                let s = self.tctx.resolve(&li);
                if let InfType::Scalar(sc) = &s {
                    if op.is_ordering() && !self.dialect.is_orderable(sc) {
                        self.error(span, format!("type `{sc}` is not orderable with `{op}`"));
                    }
                } else if matches!(s, InfType::Var(_)) {
                    if !self.resolving_pending_ops {
                        self.pending_op_checks.push(PendingOp::Bin {
                            op,
                            left: li.clone(),
                            right: ri.clone(),
                            ret: None,
                            in_qexpr,
                            span,
                        });
                    }
                } else if matches!(s, InfType::Ptr(_)) && op.is_ordering() {
                    self.error(span, format!("pointers do not support ordering `{op}`"));
                } else if op.is_ordering() && !matches!(s, InfType::Error | InfType::TypeParam { .. }) {
                    self.error(
                        span,
                        format!("type `{}` does not support ordering `{op}`", self.tctx.fmt(&s)),
                    );
                }
            }
            InfType::bool()
        } else if op.is_arithmetic() {
            if matches!(li, InfType::Var(_)) {
                let _ = self.tctx.unify(&li, &ri);
            } else if matches!(ri, InfType::Var(_)) {
                let _ = self.tctx.unify(&ri, &li);
            }
            let li = self.tctx.resolve(&li);
            let ri = self.tctx.resolve(&ri);
            match (&li, &ri) {
                (InfType::Scalar(ls), InfType::Scalar(rs)) => {
                    match self.dialect.binop_type(op, ls, rs) {
                        Some(rt) => InfType::Scalar(rt),
                        None => {
                            self.error(span, format!("operator `{op}` is not supported on `{ls}` and `{rs}`"));
                            return InfType::Error;
                        }
                    }
                }
                (InfType::Var(_), _) | (_, InfType::Var(_)) => {
                    if !self.resolving_pending_ops {
                        self.pending_op_checks.push(PendingOp::Bin {
                            op,
                            left: li.clone(),
                            right: ri.clone(),
                            ret: None,
                            in_qexpr,
                            span,
                        });
                    }
                    li
                }
                _ => {
                    self.error(
                        span,
                        format!(
                            "operator `{op}` cannot be applied to `{}` and `{}`",
                            self.tctx.fmt(&li),
                            self.tctx.fmt(&ri)
                        ),
                    );
                    return InfType::Error;
                }
            }
        } else {
            InfType::Error
        };

        if any_maybe {
            InfType::maybe(base_ret)
        } else {
            base_ret
        }
    }

    fn check_equality_type(&mut self, op: BinOp, ty: &InfType, in_qexpr: bool, span: Span) {
        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, ty);
        let resolved = self.tctx.deep_resolve(&inner);
        if in_qexpr {
            match &resolved {
                InfType::Error => {}
                InfType::Var(_) => {
                    if !self.resolving_pending_eqs {
                        self.pending_eq_checks.push((op, resolved, true, span));
                    }
                }
                InfType::Scalar(sc) => {
                    if !self.dialect.is_equatable(sc) {
                        self.error(span, format!("type `{sc}` does not support equality `{op}`"));
                    }
                }
                other => {
                    self.error(
                        span,
                        format!(
                            "query-phase equality `{op}` requires a scalar type, found `{}`",
                            self.tctx.fmt(other)
                        ),
                    );
                }
            }
            return;
        }
        let mut visited = Vec::new();
        let mut path = Vec::new();
        match self.check_script_equatable(&resolved, false, &mut visited, &mut path, 0) {
            EqCheck::Ok => {}
            EqCheck::Pending => {
                if !self.resolving_pending_eqs {
                    self.pending_eq_checks.push((op, resolved, false, span));
                }
            }
            EqCheck::Err(reason) => {
                let root_fmt = self.tctx.fmt(&resolved);
                if reason.is_empty() {
                    self.error(span, format!("type `{root_fmt}` does not support equality `{op}`"));
                } else {
                    self.error(
                        span,
                        format!("type `{root_fmt}` does not support equality `{op}`: {reason}"),
                    );
                }
            }
        }
    }

    /// Recursively checks whether a resolved script-phase type supports structural `==` / `!=`.
    /// Outer `Maybe` lifting is handled by the caller; nested `Maybe<T>` compares with 2-valued
    /// equality (`unknown == unknown` is `true`). Pointers compare by identity without
    /// dereferencing their pointee.
    fn check_script_equatable(
        &mut self,
        ty: &InfType,
        is_mat: bool,
        visited: &mut Vec<EqVisitKey>,
        path: &mut Vec<String>,
        depth: usize,
    ) -> EqCheck {
        match ty {
            InfType::Error | InfType::Unit | InfType::Ptr(_) => EqCheck::Ok,
            InfType::Var(_) => EqCheck::Pending,
            InfType::Scalar(sc) => {
                if self.dialect.is_equatable(sc) {
                    EqCheck::Ok
                } else {
                    EqCheck::Err(format_non_eq(path, &format!("`{sc}`")))
                }
            }
            InfType::Maybe(inner) => {
                self.check_script_equatable(inner, is_mat, visited, path, depth)
            }
            InfType::Materialized(inner) => {
                self.check_script_equatable(inner, true, visited, path, depth)
            }
            InfType::List(inner) => {
                path.push("list element".to_string());
                let res = self.check_script_equatable(inner, is_mat, visited, path, depth);
                path.pop();
                res
            }
            InfType::Tuple(ts) => {
                let mut saw_pending = false;
                for (i, t) in ts.iter().enumerate() {
                    path.push(format!("tuple element `{i}`"));
                    let res = self.check_script_equatable(t, is_mat, visited, path, depth);
                    path.pop();
                    match res {
                        EqCheck::Ok => {}
                        EqCheck::Pending => saw_pending = true,
                        EqCheck::Err(msg) => return EqCheck::Err(msg),
                    }
                }
                if saw_pending { EqCheck::Pending } else { EqCheck::Ok }
            }
            InfType::Record(fields) => {
                let mut saw_pending = false;
                for (name, fty) in fields {
                    path.push(format!("field `{name}`"));
                    let res = self.check_script_equatable(fty, is_mat, visited, path, depth);
                    path.pop();
                    match res {
                        EqCheck::Ok => {}
                        EqCheck::Pending => saw_pending = true,
                        EqCheck::Err(msg) => return EqCheck::Err(msg),
                    }
                }
                if saw_pending { EqCheck::Pending } else { EqCheck::Ok }
            }
            InfType::Struct { id, args, .. } => {
                if depth >= MAX_EQ_CHECK_DEPTH {
                    return EqCheck::Err(
                        "type nesting depth limit exceeded while checking equality".to_string(),
                    );
                }
                let key = EqVisitKey {
                    is_enum: false,
                    id: id.0,
                    is_mat,
                    args: args.clone(),
                };
                if visited.contains(&key) {
                    return EqCheck::Ok;
                }
                visited.push(key);
                self.ensure_struct_def(*id);
                let Some(def) = self.structs.get(id).cloned() else {
                    return EqCheck::Ok;
                };
                if def.type_params.len() != args.len() {
                    return EqCheck::Ok;
                }
                let mut saw_pending = false;
                for f in &def.fields {
                    let mut fty = InfType::from_core(&f.ty).substitute_params(args);
                    if is_mat {
                        fty = self.materialize_inf_type(fty);
                    }
                    path.push(format!("field `{}`", f.name));
                    let res = self.check_script_equatable(&fty, is_mat, visited, path, depth + 1);
                    path.pop();
                    match res {
                        EqCheck::Ok => {}
                        EqCheck::Pending => saw_pending = true,
                        EqCheck::Err(msg) => return EqCheck::Err(msg),
                    }
                }
                if saw_pending { EqCheck::Pending } else { EqCheck::Ok }
            }
            InfType::Enum { id, args, .. } => {
                if depth >= MAX_EQ_CHECK_DEPTH {
                    return EqCheck::Err(
                        "type nesting depth limit exceeded while checking equality".to_string(),
                    );
                }
                let key = EqVisitKey {
                    is_enum: true,
                    id: id.0,
                    is_mat,
                    args: args.clone(),
                };
                if visited.contains(&key) {
                    return EqCheck::Ok;
                }
                visited.push(key);
                self.ensure_enum_def(*id);
                let Some(def) = self.enums.get(id).cloned() else {
                    return EqCheck::Ok;
                };
                if def.type_params.len() != args.len() {
                    return EqCheck::Ok;
                }
                let mut saw_pending = false;
                for v in &def.variants {
                    match &v.kind {
                        EnumVariantKind::Unit => {}
                        EnumVariantKind::Tuple(ts) => {
                            for (i, t) in ts.iter().enumerate() {
                                let mut fty = InfType::from_core(t).substitute_params(args);
                                if is_mat {
                                    fty = self.materialize_inf_type(fty);
                                }
                                let seg = if ts.len() == 1 {
                                    format!("variant `{}`", v.name)
                                } else {
                                    format!("variant `{}` element `{i}`", v.name)
                                };
                                path.push(seg);
                                let res = self.check_script_equatable(
                                    &fty,
                                    is_mat,
                                    visited,
                                    path,
                                    depth + 1,
                                );
                                path.pop();
                                match res {
                                    EqCheck::Ok => {}
                                    EqCheck::Pending => saw_pending = true,
                                    EqCheck::Err(msg) => return EqCheck::Err(msg),
                                }
                            }
                        }
                        EnumVariantKind::Struct(fs) => {
                            for f in fs {
                                let mut fty = InfType::from_core(&f.ty).substitute_params(args);
                                if is_mat {
                                    fty = self.materialize_inf_type(fty);
                                }
                                path.push(format!("variant `{}` field `{}`", v.name, f.name));
                                let res = self.check_script_equatable(
                                    &fty,
                                    is_mat,
                                    visited,
                                    path,
                                    depth + 1,
                                );
                                path.pop();
                                match res {
                                    EqCheck::Ok => {}
                                    EqCheck::Pending => saw_pending = true,
                                    EqCheck::Err(msg) => return EqCheck::Err(msg),
                                }
                            }
                        }
                    }
                }
                if saw_pending { EqCheck::Pending } else { EqCheck::Ok }
            }
            InfType::TypeParam { name, .. } => {
                if path.is_empty() {
                    EqCheck::Err(format!(
                        "generic type parameter `{name}` has no equality constraint"
                    ))
                } else {
                    EqCheck::Err(format_non_eq(
                        path,
                        &format!("`{name}` (generic type parameter)"),
                    ))
                }
            }
            InfType::Rel(_)
            | InfType::First(_)
            | InfType::One(_)
            | InfType::Mod(_)
            | InfType::Fn { .. }
            | InfType::Callback { .. } => {
                EqCheck::Err(format_non_eq(path, &format!("`{}`", self.tctx.fmt(ty))))
            }
        }
    }

    fn check_in_types(&mut self, lhs: &InfType, elem: &InfType, span: Span) -> InfType {
        if !self.resolving_pending_ops && (self.is_deferred_var(lhs) || self.is_deferred_var(elem))
        {
            let ret = self.fresh_deferred_var();
            self.pending_op_checks.push(PendingOp::In {
                lhs: self.tctx.resolve(lhs),
                elem: self.tctx.resolve(elem),
                ret: ret.clone(),
                span,
            });
            return ret;
        }
        let (lm, li) = unwrap_inf_maybe(&mut self.tctx, lhs);
        let (em, ei) = unwrap_inf_maybe(&mut self.tctx, elem);
        if self.tctx.unify(&li, &ei).is_err() {
            self.error(
                span,
                format!(
                    "incompatible types in `in`: `{}` vs list element `{}`",
                    self.tctx.fmt(&li),
                    self.tctx.fmt(&ei)
                ),
            );
            return InfType::Error;
        }
        let s = self.tctx.resolve(&li);
        match &s {
            InfType::Scalar(sc) if !self.dialect.is_equatable(sc) => {
                self.error(span, format!("type `{sc}` does not support `in` membership"));
            }
            InfType::Scalar(_) | InfType::Var(_) | InfType::Error => {}
            other => {
                self.error(span, format!("`in` requires a scalar type, found `{}`", self.tctx.fmt(other)));
            }
        }
        if lm || em {
            InfType::maybe(InfType::bool())
        } else {
            InfType::bool()
        }
    }

    fn check_host_call_types(
        &mut self,
        args: &[(InfType, Span)],
        params: &[InfType],
        ret_base: &InfType,
        span: Span,
    ) -> InfType {
        if !self.resolving_pending_ops && args.iter().any(|(ty, _)| self.is_deferred_var(ty)) {
            let ret = self.fresh_deferred_var();
            self.pending_op_checks.push(PendingOp::HostCall {
                args: args
                    .iter()
                    .map(|(ty, sp)| (self.tctx.resolve(ty), *sp))
                    .collect(),
                params: params.to_vec(),
                ret_base: ret_base.clone(),
                ret: ret.clone(),
                span,
            });
            return ret;
        }
        let mut lift_maybe = false;
        let mut had_err = false;
        for ((aty, aspan), ipt) in args.iter().zip(params.iter()) {
            let (am, ainner) = unwrap_inf_maybe(&mut self.tctx, aty);
            if am && !matches!(ipt, InfType::Maybe(_)) {
                lift_maybe = true;
            }
            if let Err(msg) = self.tctx.coerce(&ainner, ipt) {
                self.error(*aspan, msg);
                had_err = true;
            }
        }
        if had_err {
            InfType::Error
        } else if lift_maybe {
            InfType::maybe(ret_base.clone())
        } else {
            ret_base.clone()
        }
    }

    // ---- Relation Operations ----

    fn expect_rel_record(&mut self, ty: &InfType, span: Span, op_name: &str) -> Option<BTreeMap<String, InfType>> {
        let r = self.tctx.resolve(ty);
        match r {
            InfType::Rel(inner) => match self.tctx.deep_resolve(&inner) {
                InfType::Record(fs) => Some(fs),
                InfType::Error => None,
                other => {
                    self.error(
                        span,
                        format!("`.{op_name}(...)` requires a relation with a known record type, found `rel {}`", self.tctx.fmt(&other)),
                    );
                    None
                }
            },
            InfType::Error => None,
            other => {
                self.error(
                    span,
                    format!("`.{op_name}(...)` requires a relation `rel R`, found `{}` (scripts do not support method syntax)", self.tctx.fmt(&other)),
                );
                None
            }
        }
    }

    fn expect_rel_any(&mut self, ty: &InfType, span: Span, op_name: &str) -> Option<InfType> {
        let r = self.tctx.resolve(ty);
        match r {
            InfType::Rel(inner) => Some(*inner),
            InfType::Error => None,
            other => {
                self.error(
                    span,
                    format!("`.{op_name}(...)` requires a relation `rel R`, found `{}`", self.tctx.fmt(&other)),
                );
                None
            }
        }
    }

    fn check_rel_op(&mut self, base: &ast::Expr, op: &ast::RelOpCall, span: Span) -> (ExprIr, InfType) {
        if let Some(sem) = &mut self.semantics {
            let (op_name, op_span) = match op {
                ast::RelOpCall::GroupBy { span, .. } => ("group_by", Span::new(span.start, span.start + 8)),
                ast::RelOpCall::Aggregate { span, .. } => ("aggregate", Span::new(span.start, span.start + 9)),
                ast::RelOpCall::Window { span, .. } => ("window", Span::new(span.start, span.start + 6)),
                ast::RelOpCall::Sort { span, .. } => ("sort", Span::new(span.start, span.start + 4)),
                ast::RelOpCall::Insert { span, .. } => ("insert", Span::new(span.start, span.start + 6)),
                ast::RelOpCall::OnConflict { span, .. } => ("on_conflict", Span::new(span.start, span.start + 11)),
                ast::RelOpCall::Named { name, .. } => (name.node.as_str(), name.span),
            };
            sem.record_resolution(
                op_span,
                Symbol {
                    name: op_name.to_string(),
                    kind: SymbolKind::RelOp,
                    def_span: None,
                    owner: None,
                    doc: None,
                    module: None,
                },
            );
        }
        let (bir, bty) = self.check_expr(base, None);
        let (bir, bty) = self.insert_auto_derefs(bir, bty, base.span);
        let is_lock_op = matches!(
            op,
            ast::RelOpCall::Named { name, .. }
                if matches!(name.node.as_str(), "lock_for_update" | "lock_for_share")
        );
        if !is_lock_op && self.expr_is_locked(&bir) {
            self.error(span, "row locking must be the final operation on a query");
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        }
        match op {
            ast::RelOpCall::GroupBy { keys, proj, .. } => {
                let Some(row_fields) = self.expect_rel_record(&bty, base.span, "group_by") else {
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                };
                let mut key_set = BTreeSet::new();
                let mut key_names = Vec::new();
                for k in keys {
                    if !row_fields.contains_key(&k.node) {
                        self.error(k.span, format!("unknown grouping key field `{}`", k.node));
                    }
                    if !key_set.insert(k.node.clone()) {
                        self.error(k.span, format!("duplicate grouping key `{}`", k.node));
                    }
                    key_names.push(k.node.clone());
                }
                let row_ty = InfType::Record(row_fields);
                self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                let (cb_ir, cb_ty) = self.check_query_callback(
                    proj,
                    Some(row_ty),
                    None,
                    Some(AggCtx::GroupLevel { keys: key_set }),
                );
                self.pending_row_owners.clear();
                let out_row = self.extract_callback_record_ret(&cb_ty, proj.span, "group_by");
                self.make_expr(
                    ExprIrKind::RelOp {
                        base: Box::new(bir),
                        op: RelOpIr::GroupBy {
                            keys: key_names,
                            proj: cb_ir,
                        },
                    },
                    InfType::rel(out_row),
                    span,
                )
            }
            ast::RelOpCall::Aggregate { proj, .. } => {
                let Some(row_fields) = self.expect_rel_record(&bty, base.span, "aggregate") else {
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                };
                let row_ty = InfType::Record(row_fields);
                self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                let (cb_ir, cb_ty) = self.check_query_callback(
                    proj,
                    Some(row_ty),
                    None,
                    Some(AggCtx::GroupLevel {
                        keys: BTreeSet::new(),
                    }),
                );
                self.pending_row_owners.clear();
                let out_row = self.extract_callback_record_ret(&cb_ty, proj.span, "aggregate");
                self.make_expr(
                    ExprIrKind::RelOp {
                        base: Box::new(bir),
                        op: RelOpIr::Aggregate { proj: cb_ir },
                    },
                    InfType::rel(out_row),
                    span,
                )
            }
            ast::RelOpCall::Window {
                partition_by,
                order_by,
                frame,
                proj,
                ..
            } => {
                let Some(row_fields) = self.expect_rel_record(&bty, base.span, "window") else {
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                };
                let mut part_set = BTreeSet::new();
                let mut part_names = Vec::with_capacity(partition_by.len());
                for k in partition_by {
                    if !row_fields.contains_key(&k.node) {
                        self.error(k.span, format!("unknown partition key field `{}`", k.node));
                    }
                    if !part_set.insert(k.node.clone()) {
                        self.error(k.span, format!("duplicate partition key `{}`", k.node));
                    }
                    part_names.push(k.node.clone());
                }
                let mut sort_irs = Vec::with_capacity(order_by.len());
                for k in order_by {
                    if let Some(fty) = row_fields.get(&k.field.node) {
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, fty);
                        if let InfType::Scalar(sc) = &inner
                            && !self.dialect.is_orderable(sc)
                        {
                            self.error(
                                k.field.span,
                                format!("cannot sort by non-orderable field `{}` of type `{sc}`", k.field.node),
                            );
                        }
                    } else {
                        self.error(k.field.span, format!("unknown sort field `{}`", k.field.node));
                    }
                    sort_irs.push(SortKeyIr {
                        field: k.field.node.clone(),
                        dir: k.dir,
                        unknowns: k.unknowns,
                    });
                }
                if let Some(f) = frame {
                    let bound_rank = |b: rpcql_core::WindowFrameBound| -> Option<i128> {
                        match b {
                            rpcql_core::WindowFrameBound::UnboundedPreceding
                            | rpcql_core::WindowFrameBound::UnboundedFollowing => None,
                            rpcql_core::WindowFrameBound::Preceding(n) => Some(-(n as i128)),
                            rpcql_core::WindowFrameBound::CurrentRow => Some(0),
                            rpcql_core::WindowFrameBound::Following(n) => Some(n as i128),
                        }
                    };
                    if let (Some(s), Some(e)) = (bound_rank(f.node.start), bound_rank(f.node.end))
                        && s > e
                    {
                        self.error(f.span, "window frame start cannot follow frame end");
                    }
                    let has_offset = matches!(
                        f.node.start,
                        rpcql_core::WindowFrameBound::Preceding(_)
                            | rpcql_core::WindowFrameBound::Following(_)
                    ) || matches!(
                        f.node.end,
                        rpcql_core::WindowFrameBound::Preceding(_)
                            | rpcql_core::WindowFrameBound::Following(_)
                    );
                    if f.node.mode == rpcql_core::WindowFrameMode::Range && has_offset {
                        if order_by.len() != 1 {
                            self.error(
                                f.span,
                                "`range` frame with an explicit offset requires a single `sort(...)` key",
                            );
                        } else if let Some(fty) = row_fields.get(&order_by[0].field.node) {
                            let (_, inner) = unwrap_inf_maybe(&mut self.tctx, fty);
                            if let InfType::Scalar(sc) = &inner
                                && !self.dialect.is_numeric(sc)
                            {
                                self.error(
                                    f.span,
                                    format!(
                                        "`range` frame with a numeric offset requires a numeric `sort` key, found `{}` of type `{sc}`",
                                        order_by[0].field.node
                                    ),
                                );
                            }
                        }
                    }
                }
                let has_sort = !order_by.is_empty();
                let has_frame = frame.is_some();
                let row_ty = InfType::Record(row_fields);
                self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                let (cb_ir, cb_ty) = self.check_query_callback(
                    proj,
                    Some(row_ty),
                    None,
                    Some(AggCtx::WindowLevel { has_sort, has_frame }),
                );
                self.pending_row_owners.clear();
                let out_row = self.extract_callback_record_ret(&cb_ty, proj.span, "window");
                self.make_expr(
                    ExprIrKind::RelOp {
                        base: Box::new(bir),
                        op: RelOpIr::Window {
                            partition_by: part_names,
                            order_by: sort_irs,
                            frame: frame.as_ref().map(|f| f.node),
                            proj: cb_ir,
                        },
                    },
                    InfType::rel(out_row),
                    span,
                )
            }
            ast::RelOpCall::Sort { keys, .. } => {
                let Some(row_fields) = self.expect_rel_record(&bty, base.span, "sort") else {
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                };
                let mut key_irs = Vec::new();
                for k in keys {
                    if let Some(fty) = row_fields.get(&k.field.node) {
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, fty);
                        if let InfType::Scalar(sc) = &inner {
                            if !self.dialect.is_orderable(sc) {
                                self.error(k.field.span, format!("cannot sort by non-orderable field `{}` of type `{sc}`", k.field.node));
                            }
                        }
                    } else {
                        self.error(k.field.span, format!("unknown sort field `{}`", k.field.node));
                    }
                    key_irs.push(SortKeyIr {
                        field: k.field.node.clone(),
                        dir: k.dir,
                        unknowns: k.unknowns,
                    });
                }
                self.make_expr(
                    ExprIrKind::RelOp {
                        base: Box::new(bir),
                        op: RelOpIr::Sort { keys: key_irs },
                    },
                    bty,
                    span,
                )
            }
            ast::RelOpCall::Insert { source, .. } => {
                let Some(row_fields) = self.expect_rel_record(&bty, base.span, "insert") else {
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                };
                let source_ir = match source {
                    ast::InsertSource::Record { items, .. } => {
                        let mut qctx = QueryCtx {
                            rows: HashMap::new(),
                            row_owners: HashMap::new(),
                            captures: Vec::new(),
                            agg_ctx: None,
                        };
                        let mut seen = HashSet::new();
                        let mut lowered = Vec::new();
                        for item in items {
                            let (col_ident, val_qexpr, val_span) = match item {
                                ast::RecordLitItem::Assign { name, value } => {
                                    (name.clone(), value.clone(), value.span)
                                }
                                ast::RecordLitItem::Shorthand { base: rec, field } => {
                                    let q = QExpr {
                                        kind: QExprKind::FieldAccess {
                                            base: Box::new(QExpr {
                                                kind: QExprKind::Ident(rec.clone()),
                                                span: rec.span,
                                            }),
                                            field: field.clone(),
                                        },
                                        span: rec.span.merge(field.span),
                                    };
                                    (field.clone(), q, field.span)
                                }
                                ast::RecordLitItem::BareShorthand(ident) => {
                                    let q = QExpr {
                                        kind: QExprKind::Ident(ident.clone()),
                                        span: ident.span,
                                    };
                                    (ident.clone(), q, ident.span)
                                }
                            };
                            if !seen.insert(col_ident.node.clone()) {
                                self.error(
                                    col_ident.span,
                                    format!("duplicate column `{}` in `insert`", col_ident.node),
                                );
                            }
                            let exp = row_fields.get(&col_ident.node).cloned();
                            if exp.is_none() {
                                self.error(
                                    col_ident.span,
                                    format!("unknown column `{}` in `insert`", col_ident.node),
                                );
                            }
                            let (val_ir, val_ty) =
                                self.check_qexpr(&val_qexpr, &mut qctx, exp.as_ref());
                            if let Some(exp_ty) = &exp {
                                if let Err(msg) = self.tctx.coerce(&val_ty, exp_ty) {
                                    self.error(val_span, format!("column `{}`: {msg}", col_ident.node));
                                }
                            }
                            lowered.push((col_ident.node, val_ir));
                        }
                        let body = ScalarIr {
                            kind: ScalarIrKind::RecordLit(lowered),
                            ty: Type::Record(rpcql_core::RecordType::empty()),
                        };
                        InsertSourceIr::Values(QueryCallbackIr {
                            param: QueryParamIr::Wildcard,
                            param_type: Type::Unit,
                            body,
                            captures: qctx.captures,
                        })
                    }
                    ast::InsertSource::Expr(rel_expr) => {
                        let (rir, rty) = self.check_expr(rel_expr, None);
                        let resolved_rty = self.tctx.deep_resolve(&rty);
                        match resolved_rty {
                            InfType::List(elem) => {
                                let elem_r = self.tctx.deep_resolve(&elem);
                                let columns = match elem_r {
                                    InfType::Struct { id, name, args } => self
                                        .check_insert_struct_columns(
                                            id,
                                            &name,
                                            &args,
                                            &row_fields,
                                            rel_expr.span,
                                            "bulk `insert`",
                                        ),
                                    InfType::Var(_) => {
                                        self.error(
                                            rel_expr.span,
                                            "cannot infer element struct type for bulk `insert`; add a type annotation",
                                        );
                                        Vec::new()
                                    }
                                    InfType::Error => Vec::new(),
                                    other => {
                                        self.error(
                                            rel_expr.span,
                                            format!(
                                                "bulk `insert` expects `List<Struct>`, found `List<{}>`",
                                                self.tctx.fmt(&other)
                                            ),
                                        );
                                        Vec::new()
                                    }
                                };
                                InsertSourceIr::List {
                                    expr: Box::new(rir),
                                    columns,
                                }
                            }
                            InfType::Struct { id, name, args } => {
                                let columns = self.check_insert_struct_columns(
                                    id,
                                    &name,
                                    &args,
                                    &row_fields,
                                    rel_expr.span,
                                    "`insert`",
                                );
                                InsertSourceIr::Struct {
                                    expr: Box::new(rir),
                                    columns,
                                }
                            }
                            InfType::Rel(_) => {
                                if let Some(src_fields) =
                                    self.expect_rel_record(&resolved_rty, rel_expr.span, "insert")
                                {
                                    for (col, src_ty) in &src_fields {
                                        match row_fields.get(col) {
                                            Some(dst_ty) => {
                                                if let Err(msg) = self.tctx.coerce(src_ty, dst_ty) {
                                                    self.error(
                                                        rel_expr.span,
                                                        format!("insert column `{col}`: {msg}"),
                                                    );
                                                }
                                            }
                                            None => {
                                                self.error(
                                                    rel_expr.span,
                                                    format!("unknown column `{col}` in `insert`"),
                                                );
                                            }
                                        }
                                    }
                                }
                                InsertSourceIr::Rel(Box::new(rir))
                            }
                            InfType::Var(_) => {
                                self.error(
                                    rel_expr.span,
                                    "cannot infer argument type for `insert`; add a type annotation",
                                );
                                let _ = self.tctx.unify(&resolved_rty, &InfType::Error);
                                InsertSourceIr::Rel(Box::new(rir))
                            }
                            InfType::Error => InsertSourceIr::Rel(Box::new(rir)),
                            other => {
                                self.error(
                                    rel_expr.span,
                                    format!(
                                        "`.insert(...)` expects a record literal, `struct`, `List<struct>`, or `rel R`, found `{}`",
                                        self.tctx.fmt(&other)
                                    ),
                                );
                                InsertSourceIr::Rel(Box::new(rir))
                            }
                        }
                    }
                };
                self.make_expr(
                    ExprIrKind::Insert {
                        base: Box::new(bir),
                        source: source_ir,
                    },
                    InfType::mod_ty(InfType::int()),
                    span,
                )
            }
            ast::RelOpCall::OnConflict {
                target, updater, ..
            } => {
                if !target.is_empty() && !self.dialect.capabilities().targeted_on_conflict {
                    self.error(
                        span,
                        format!(
                            "dialect `{}` does not support targeted `on_conflict(:col, ...)` columns",
                            self.dialect.name()
                        ),
                    );
                }
                let resolved_b = self.tctx.deep_resolve(&bty);
                if matches!(bir.kind, ExprIrKind::ModNoop) {
                    self.error(span, "cannot call `.on_conflict(...)` on `mod::noop`");
                    if let InfType::Mod(ref inner) = resolved_b
                        && matches!(inner.as_ref(), InfType::Var(_))
                    {
                        let _ = self.tctx.unify(inner, &InfType::Error);
                    }
                    return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                match &resolved_b {
                    InfType::Mod(inner)
                        if matches!(inner.as_ref(), InfType::Scalar(s) if s.0 == "int") => {}
                    InfType::Mod(inner)
                        if matches!(
                            inner.as_ref(),
                            InfType::Rel(_) | InfType::First(_) | InfType::One(_)
                        ) =>
                    {
                        self.error(
                            span,
                            "`on_conflict` must be called before `returning` on an `insert`",
                        );
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    InfType::Mod(inner) if matches!(inner.as_ref(), InfType::Var(_)) => {
                        self.error(
                            base.span,
                            "`on_conflict` requires a `mod int` `insert` receiver (cannot be called on an unconstrained `mod::noop`)",
                        );
                        let _ = self.tctx.unify(inner, &InfType::Error);
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    InfType::Error => {
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    other => {
                        self.error(
                            base.span,
                            format!(
                                "`on_conflict` requires a `mod int` `insert` receiver, found `{}`",
                                self.tctx.fmt(other)
                            ),
                        );
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                }
                let Some(row_ty) = self.mod_target_row(&bir) else {
                    self.error(
                        base.span,
                        "cannot call `on_conflict` because the target table is not uniquely known (attach `.on_conflict(...)` directly to `insert`)",
                    );
                    return self.make_expr(
                        ExprIrKind::Literal(Literal::Unit),
                        InfType::Error,
                        span,
                    );
                };
                let row_fields = match self.tctx.deep_resolve(&row_ty) {
                    InfType::Record(fs) => fs,
                    _ => BTreeMap::new(),
                };
                let mut seen_target = HashSet::new();
                let mut target_cols = Vec::with_capacity(target.len());
                for ident in target {
                    if !seen_target.insert(ident.node.as_str()) {
                        self.error(
                            ident.span,
                            format!("duplicate conflict target column `{}`", ident.node),
                        );
                        continue;
                    }
                    if !row_fields.contains_key(&ident.node) {
                        self.error(
                            ident.span,
                            format!("unknown conflict target column `{}`", ident.node),
                        );
                        continue;
                    }
                    target_cols.push(ident.node.clone());
                }
                let updater_ir = if let Some(upd_expr) = updater {
                    let ret_var = self.tctx.fresh_var();
                    let exp_cb = InfType::Callback {
                        param: Box::new(InfType::Tuple(vec![row_ty.clone(), row_ty.clone()])),
                        ret: Box::new(ret_var),
                    };
                    let tbl = self.expr_table_owner(&bir);
                    self.pending_row_owners = vec![tbl.clone(), tbl];
                    let (uir, uty) = self.check_expr(upd_expr, Some(&exp_cb));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&uty, &exp_cb, upd_expr.span, "on_conflict");
                    let resolved_u = self.tctx.deep_resolve(&uty);
                    if let InfType::Callback { ret, .. } = resolved_u {
                        let ret_r = self.tctx.deep_resolve(&ret);
                        match ret_r {
                            InfType::Record(ret_fields) => {
                                for (col, actual_ty) in &ret_fields {
                                    match row_fields.get(col) {
                                        Some(exp_ty) => {
                                            if let Err(msg) = self.tctx.coerce(actual_ty, exp_ty) {
                                                self.error(
                                                    upd_expr.span,
                                                    format!("on_conflict column `{col}`: {msg}"),
                                                );
                                            }
                                        }
                                        None => {
                                            self.error(
                                                upd_expr.span,
                                                format!("unknown column `{col}` in `on_conflict`"),
                                            );
                                        }
                                    }
                                }
                                if ret_fields.len() != row_fields.len() {
                                    self.error(
                                        upd_expr.span,
                                        "`on_conflict` callback must preserve all columns of the target row (use `existing { col: val }`)",
                                    );
                                }
                            }
                            InfType::Error => {}
                            other => {
                                self.error(
                                    upd_expr.span,
                                    format!(
                                        "`on_conflict` callback must return a record update `existing {{ ... }}`, found `{}`",
                                        self.tctx.fmt(&other)
                                    ),
                                );
                            }
                        }
                    }
                    Some(Box::new(uir))
                } else {
                    None
                };
                self.make_expr(
                    ExprIrKind::OnConflict {
                        base: Box::new(bir),
                        target: target_cols,
                        updater: updater_ir,
                    },
                    InfType::mod_ty(InfType::int()),
                    span,
                )
            }
            ast::RelOpCall::Named { name, args, .. } => match name.node.as_str() {
                "filter" => {
                    let Some(row_ty) = self.expect_rel_any(&bty, base.span, "filter") else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if args.len() != 1 {
                        self.error(span, format!("`filter` expects 1 argument, found {}", args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let exp_cb = InfType::Callback {
                        param: Box::new(row_ty),
                        ret: Box::new(InfType::maybe(InfType::bool())),
                    };
                    self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                    let (pir, pty) = self.check_expr(&args[0], Some(&exp_cb));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&pty, &exp_cb, args[0].span, "filter");
                    self.check_callback_returns_bool3(&pty, args[0].span, "filter");
                    self.make_expr(
                        ExprIrKind::RelOp {
                            base: Box::new(bir),
                            op: RelOpIr::Filter {
                                pred: Box::new(pir),
                            },
                        },
                        bty,
                        span,
                    )
                }
                "map" => {
                    let Some(row_ty) = self.expect_rel_any(&bty, base.span, "map") else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if args.len() != 1 {
                        self.error(span, format!("`map` expects 1 argument, found {}", args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let ret_var = self.tctx.fresh_var();
                    let exp_cb = InfType::Callback {
                        param: Box::new(row_ty),
                        ret: Box::new(ret_var),
                    };
                    self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                    let (pir, pty) = self.check_expr(&args[0], Some(&exp_cb));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&pty, &exp_cb, args[0].span, "map");
                    let out_row = self.extract_callback_record_ret(&pty, args[0].span, "map");
                    self.make_expr(
                        ExprIrKind::RelOp {
                            base: Box::new(bir),
                            op: RelOpIr::Map {
                                proj: Box::new(pir),
                            },
                        },
                        InfType::rel(out_row),
                        span,
                    )
                }
                "inner_join" => self.check_join(JoinKind::Inner, bir, &bty, base.span, args, span),
                "left_join" => self.check_join(JoinKind::Left, bir, &bty, base.span, args, span),
                "right_join" => self.check_join(JoinKind::Right, bir, &bty, base.span, args, span),
                "outer_join" => {
                    if !self.dialect.capabilities().full_outer_join {
                        self.error(
                            span,
                            format!(
                                "dialect `{}` does not support `outer_join` (FULL OUTER JOIN)",
                                self.dialect.name()
                            ),
                        );
                    }
                    self.check_join(JoinKind::Outer, bir, &bty, base.span, args, span)
                }
                "cross_join" => self.check_join(JoinKind::Cross, bir, &bty, base.span, args, span),
                "filter_join" => self.check_join(JoinKind::Filter, bir, &bty, base.span, args, span),
                "exclude_join" => self.check_join(JoinKind::Exclude, bir, &bty, base.span, args, span),
                "limit" | "offset" => {
                    if self.expect_rel_any(&bty, base.span, &name.node).is_none() {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    if args.len() != 1 {
                        self.error(span, format!("`{}` expects 1 argument, found {}", name.node, args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let (cir, cty) = self.check_expr(&args[0], Some(&InfType::int()));
                    if let Err(msg) = self.tctx.unify(&cty, &InfType::int()) {
                        self.error(args[0].span, format!("`{}` expects plain `int`: {msg}", name.node));
                    }
                    let op = if name.node == "limit" {
                        RelOpIr::Limit {
                            count: Box::new(cir),
                        }
                    } else {
                        RelOpIr::Offset {
                            count: Box::new(cir),
                        }
                    };
                    self.make_expr(
                        ExprIrKind::RelOp {
                            base: Box::new(bir),
                            op,
                        },
                        bty,
                        span,
                    )
                }
                "distinct" => {
                    if self.expect_rel_any(&bty, base.span, "distinct").is_none() {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    if !args.is_empty() {
                        self.error(span, format!("`distinct` expects 0 arguments, found {}", args.len()));
                    }
                    self.make_expr(
                        ExprIrKind::RelOp {
                            base: Box::new(bir),
                            op: RelOpIr::Distinct,
                        },
                        bty,
                        span,
                    )
                }
                "union" | "union_all" | "intersect" | "except" => {
                    let kind = match name.node.as_str() {
                        "union" => SetOpKind::Union,
                        "union_all" => SetOpKind::UnionAll,
                        "intersect" => SetOpKind::Intersect,
                        _ => SetOpKind::Except,
                    };
                    let Some(row_ty) = self.expect_rel_any(&bty, base.span, &name.node) else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if args.len() != 1 {
                        self.error(span, format!("`{}` expects 1 argument, found {}", name.node, args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let (rir, rty) = self.check_expr(&args[0], Some(&bty));
                    if let Err(msg) = self.tctx.unify(&bty, &rty) {
                        self.error(args[0].span, format!("`{}` requires identical relation schemas: {msg}", name.node));
                    }
                    self.make_expr(
                        ExprIrKind::RelOp {
                            base: Box::new(bir),
                            op: RelOpIr::SetOp {
                                kind,
                                right: Box::new(rir),
                            },
                        },
                        InfType::rel(row_ty),
                        span,
                    )
                }
                "update" => {
                    let Some(row_fields) = self.expect_rel_record(&bty, base.span, "update") else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if args.len() != 1 {
                        self.error(span, format!("`update` expects 1 argument, found {}", args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let row_ty = InfType::Record(row_fields.clone());
                    let ret_var = self.tctx.fresh_var();
                    let exp_cb = InfType::Callback {
                        param: Box::new(row_ty.clone()),
                        ret: Box::new(ret_var),
                    };
                    self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                    let (uir, uty) = self.check_expr(&args[0], Some(&exp_cb));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&uty, &exp_cb, args[0].span, "update");
                    self.check_updater_return_type(&uty, &row_fields, args[0].span, "update");
                    self.make_expr(
                        ExprIrKind::Update {
                            base: Box::new(bir),
                            updater: Box::new(uir),
                        },
                        InfType::mod_ty(InfType::int()),
                        span,
                    )
                }
                "update_from_join" => {
                    let Some(row_fields) = self.expect_rel_record(&bty, base.span, "update_from_join") else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    if args.len() != 3 {
                        self.error(
                            span,
                            format!(
                                "`update_from_join` expects 3 arguments (source, pred, updater), found {}",
                                args.len()
                            ),
                        );
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let (src_ir, src_ty) = self.check_expr(&args[0], None);
                    let Some(src_fields) = self.expect_rel_record(&src_ty, args[0].span, "update_from_join") else {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    let pair_param = InfType::Tuple(vec![
                        InfType::Record(row_fields.clone()),
                        InfType::Record(src_fields),
                    ]);
                    let pair_owners = vec![self.expr_table_owner(&bir), self.expr_table_owner(&src_ir)];
                    let exp_pred = InfType::Callback {
                        param: Box::new(pair_param.clone()),
                        ret: Box::new(InfType::maybe(InfType::bool())),
                    };
                    self.pending_row_owners = pair_owners.clone();
                    let (pir, pty) = self.check_expr(&args[1], Some(&exp_pred));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&pty, &exp_pred, args[1].span, "update_from_join");
                    self.check_callback_returns_bool3(&pty, args[1].span, "update_from_join");

                    let ret_var = self.tctx.fresh_var();
                    let exp_upd = InfType::Callback {
                        param: Box::new(pair_param),
                        ret: Box::new(ret_var),
                    };
                    self.pending_row_owners = pair_owners;
                    let (uir, uty) = self.check_expr(&args[2], Some(&exp_upd));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&uty, &exp_upd, args[2].span, "update_from_join");
                    self.check_updater_return_type(&uty, &row_fields, args[2].span, "update_from_join");
                    self.make_expr(
                        ExprIrKind::UpdateFrom {
                            base: Box::new(bir),
                            source: Box::new(src_ir),
                            pred: Box::new(pir),
                            updater: Box::new(uir),
                        },
                        InfType::mod_ty(InfType::int()),
                        span,
                    )
                }
                "delete" => {
                    if self.expect_rel_record(&bty, base.span, "delete").is_none() {
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    if !args.is_empty() {
                        self.error(span, format!("`delete` expects 0 arguments, found {}", args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    self.make_expr(
                        ExprIrKind::Delete {
                            base: Box::new(bir),
                        },
                        InfType::mod_ty(InfType::int()),
                        span,
                    )
                }
                op_name @ ("first" | "one") => {
                    self.check_row_cardinality_op(bir, &bty, base.span, args, span, op_name)
                }
                op_name @ ("lock_for_update" | "lock_for_share") => {
                    let mode = if op_name == "lock_for_update" {
                        RowLockMode::Update
                    } else {
                        RowLockMode::Share
                    };
                    if !self.in_query || !self.fn_captures.is_empty() {
                        self.error(
                            span,
                            format!(
                                "`.{op_name}(...)` can only be used directly inside a `query` (not in helper `fn`s, closures, `modify`, or tests)"
                            ),
                        );
                    }
                    let caps = self.dialect.capabilities();
                    if !caps.row_locking {
                        self.error(
                            span,
                            format!(
                                "dialect `{}` does not support row locking (`.{op_name}`)",
                                self.dialect.name()
                            ),
                        );
                    }
                    let wait = match args.as_slice() {
                        [] => RowLockWait::Wait,
                        [arg] => match &arg.kind {
                            ast::ExprKind::Path(p) if p.is_single() => {
                                match p.first().node.as_str() {
                                    "nowait" => RowLockWait::NoWait,
                                    "skip_locked" => RowLockWait::SkipLocked,
                                    other => {
                                        self.error(
                                            arg.span,
                                            format!(
                                                "unknown `{op_name}` modifier `{other}` (expected `nowait` or `skip_locked`)"
                                            ),
                                        );
                                        RowLockWait::Wait
                                    }
                                }
                            }
                            _ => {
                                self.error(
                                    arg.span,
                                    format!(
                                        "`{op_name}` modifier must be `nowait` or `skip_locked`"
                                    ),
                                );
                                RowLockWait::Wait
                            }
                        },
                        _ => {
                            self.error(
                                span,
                                format!(
                                    "`{op_name}` expects at most 1 argument (`nowait` or `skip_locked`), found {}",
                                    args.len()
                                ),
                            );
                            RowLockWait::Wait
                        }
                    };
                    if mode == RowLockMode::Share
                        && wait != RowLockWait::Wait
                        && caps.row_locking
                        && !caps.row_lock_share_modifiers
                    {
                        let mod_name = match wait {
                            RowLockWait::NoWait => "nowait",
                            RowLockWait::SkipLocked => "skip_locked",
                            RowLockWait::Wait => unreachable!(),
                        };
                        self.error(
                            span,
                            format!(
                                "dialect `{}` does not support `{mod_name}` on `lock_for_share`",
                                self.dialect.name()
                            ),
                        );
                    }
                    let resolved_b = self.tctx.resolve(&bty);
                    match &resolved_b {
                        InfType::Rel(_) | InfType::First(_) | InfType::One(_) => {}
                        InfType::Error => {
                            return self.make_expr(
                                ExprIrKind::Literal(Literal::Unit),
                                InfType::Error,
                                span,
                            );
                        }
                        other => {
                            self.error(
                                base.span,
                                format!(
                                    "`.{op_name}(...)` requires a `rel R`, `First<R>`, or `One<R>` receiver, found `{}`",
                                    self.tctx.fmt(other)
                                ),
                            );
                            return self.make_expr(
                                ExprIrKind::Literal(Literal::Unit),
                                InfType::Error,
                                span,
                            );
                        }
                    }
                    if self.expr_is_locked(&bir) {
                        self.error(span, "cannot apply row locking more than once on a query");
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    if let Some(bad_op) = self.unallowed_lock_op(&bir) {
                        self.error(
                            span,
                            format!("cannot apply `.{op_name}(...)` to a query using `{bad_op}`"),
                        );
                    }
                    self.current_query_uses_lock = true;
                    self.make_expr(
                        ExprIrKind::Lock {
                            base: Box::new(bir),
                            lock: RowLock { mode, wait },
                        },
                        bty,
                        span,
                    )
                }
                "returning" => {
                    if !self.dialect.capabilities().returning {
                        self.error(
                            span,
                            format!(
                                "dialect `{}` does not support `returning` (RETURNING clause)",
                                self.dialect.name()
                            ),
                        );
                    }
                    if args.len() != 1 {
                        self.error(span, format!("`returning` expects 1 argument, found {}", args.len()));
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    let resolved_b = self.tctx.deep_resolve(&bty);
                    if matches!(bir.kind, ExprIrKind::ModNoop) {
                        self.error(span, "cannot call `.returning(...)` on `mod::noop`");
                        if let InfType::Mod(ref inner) = resolved_b
                            && matches!(inner.as_ref(), InfType::Var(_))
                        {
                            let _ = self.tctx.unify(inner, &InfType::Error);
                        }
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    match &resolved_b {
                        InfType::Mod(inner) if matches!(inner.as_ref(), InfType::Scalar(s) if s.0 == "int") => {}
                        InfType::Mod(inner)
                            if matches!(
                                inner.as_ref(),
                                InfType::Rel(_) | InfType::First(_) | InfType::One(_)
                            ) =>
                        {
                            self.error(span, "cannot call `returning` more than once on a modification");
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        }
                        InfType::Mod(inner) if matches!(inner.as_ref(), InfType::Var(_)) => {
                            self.error(
                                base.span,
                                "`returning` requires a `mod int` receiver with a known target table (cannot be called on an unconstrained `mod::noop`)",
                            );
                            let _ = self.tctx.unify(inner, &InfType::Error);
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        }
                        InfType::Error => {
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        }
                        other => {
                            self.error(
                                base.span,
                                format!("`returning` requires a `mod int` receiver, found `{}`", self.tctx.fmt(other)),
                            );
                            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                        }
                    }
                    let Some(row_ty) = self.mod_target_row(&bir) else {
                        self.error(
                            base.span,
                            "cannot call `returning` because the target table is not uniquely known (attach `.returning(...)` directly to `insert` or `update`, or inside each branch)",
                        );
                        return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
                    };
                    let ret_var = self.tctx.fresh_var();
                    let exp_cb = InfType::Callback {
                        param: Box::new(row_ty),
                        ret: Box::new(ret_var),
                    };
                    self.pending_row_owners = vec![self.expr_table_owner(&bir)];
                    let (pir, pty) = self.check_expr(&args[0], Some(&exp_cb));
                    self.pending_row_owners.clear();
                    self.check_callback_param(&pty, &exp_cb, args[0].span, "returning");
                    let out_row = self.extract_callback_record_ret(&pty, args[0].span, "returning");
                    self.make_expr(
                        ExprIrKind::Returning {
                            base: Box::new(bir),
                            proj: Box::new(pir),
                        },
                        InfType::mod_ty(InfType::rel(out_row)),
                        span,
                    )
                }
                other => {
                    self.error(
                        name.span,
                        format!("unknown relation or modification operation `{other}` (note: scripts do not support method syntax)"),
                    );
                    self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span)
                }
            },
        }
    }

    fn check_insert_struct_columns(
        &mut self,
        id: StructId,
        name: &str,
        args: &[InfType],
        row_fields: &BTreeMap<String, InfType>,
        span: Span,
        label: &str,
    ) -> Vec<(String, Type)> {
        self.ensure_struct_def(id);
        let mut columns = Vec::new();
        if let Some(def) = self.structs.get(&id).cloned() {
            if def.fields.is_empty() {
                self.error(
                    span,
                    format!(
                        "{label} requires a struct with at least one field (struct `{name}` is empty)"
                    ),
                );
            }
            for f in &def.fields {
                let src_ty = InfType::from_core(&f.ty).substitute_params(args);
                match row_fields.get(&f.name) {
                    Some(dst_ty) => {
                        if let Err(msg) = self.tctx.coerce(&src_ty, dst_ty) {
                            self.error(span, format!("insert column `{}`: {msg}", f.name));
                        }
                        let enc = self.encode_type(dst_ty, span);
                        columns.push((f.name.clone(), enc));
                    }
                    None => {
                        self.error(span, format!("unknown column `{}` in `insert`", f.name));
                    }
                }
            }
        }
        columns
    }

    fn check_row_cardinality_op(
        &mut self,
        bir: ExprIr,
        bty: &InfType,
        base_span: Span,
        args: &[ast::Expr],
        span: Span,
        op_name: &str,
    ) -> (ExprIr, InfType) {
        let wrap_row = |row: InfType| {
            if op_name == "first" {
                InfType::first(row)
            } else {
                InfType::one(row)
            }
        };
        let resolved_b = self.tctx.resolve(bty);
        let out_ty = match resolved_b {
            InfType::Rel(row_ty) => wrap_row(*row_ty),
            InfType::First(_) | InfType::One(_) => {
                self.error(
                    base_span,
                    format!(
                        "cannot call `.{op_name}()` on `{}` (already a single-row query)",
                        self.tctx.fmt(&resolved_b)
                    ),
                );
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
            InfType::Mod(inner) => {
                let resolved_inner = self.tctx.resolve(&inner);
                match resolved_inner {
                    InfType::Rel(row_ty) => {
                        if op_name == "one" && matches!(bir.kind, ExprIrKind::ModNoop) {
                            self.error(
                                span,
                                "cannot call `.one()` on `mod::noop` because a no-op always yields 0 rows",
                            );
                            return self.make_expr(
                                ExprIrKind::Literal(Literal::Unit),
                                InfType::Error,
                                span,
                            );
                        }
                        InfType::mod_ty(wrap_row(*row_ty))
                    }
                    InfType::Scalar(ref s) if s.as_str() == "int" => {
                        self.error(
                            base_span,
                            format!(
                                "`.{op_name}()` on a modification requires `.returning(...)` first, found `mod int`"
                            ),
                        );
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    InfType::First(_) | InfType::One(_) => {
                        self.error(
                            base_span,
                            format!(
                                "cannot call `.{op_name}()` on `{}` (already a single-row modification)",
                                self.tctx.fmt(&InfType::mod_ty(resolved_inner))
                            ),
                        );
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    InfType::Var(_) => {
                        let msg = if matches!(bir.kind, ExprIrKind::ModNoop) {
                            format!(
                                "cannot call `.{op_name}()` on `mod::noop` without an explicit `mod rel {{ ... }}` type"
                            )
                        } else {
                            format!(
                                "cannot infer receiver type for `.{op_name}()`; add a `mod rel {{ ... }}` type annotation"
                            )
                        };
                        self.error(base_span, msg);
                        let _ = self.tctx.unify(&inner, &InfType::Error);
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    InfType::Error => {
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    other => {
                        self.error(
                            base_span,
                            format!(
                                "`.{op_name}()` on a modification requires `mod rel R`, found `mod {}`",
                                self.tctx.fmt(&other)
                            ),
                        );
                        return self.make_expr(
                            ExprIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                }
            }
            InfType::Error => {
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
            other => {
                self.error(
                    base_span,
                    format!(
                        "`.{op_name}(...)` requires a relation `rel R` or `mod rel R`, found `{}`",
                        self.tctx.fmt(&other)
                    ),
                );
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
        };
        if !args.is_empty() {
            self.error(
                span,
                format!("`{op_name}` expects 0 arguments, found {}", args.len()),
            );
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        }
        let kind = if op_name == "first" {
            ExprIrKind::First(Box::new(bir))
        } else {
            ExprIrKind::One(Box::new(bir))
        };
        self.make_expr(kind, out_ty, span)
    }

    fn check_pending_mod_noops(&mut self) {
        let pending = std::mem::take(&mut self.pending_mod_noop_checks);
        for (inner, span) in pending {
            let resolved = self.tctx.deep_resolve(&inner);
            match &resolved {
                InfType::Error => {}
                InfType::Scalar(s) if s.as_str() == "int" => {}
                InfType::Rel(_) | InfType::First(_) => {}
                InfType::One(_) => {
                    self.error(
                        span,
                        format!(
                            "`mod::noop` cannot be used as `mod {}` because a no-op always yields 0 rows",
                            self.tctx.fmt(&resolved)
                        ),
                    );
                }
                InfType::Var(_) => {
                    self.error(
                        span,
                        "cannot infer type of `mod::noop`; add a type annotation (e.g. `mod int`, `mod rel { ... }`, or `mod First<{ ... }>`)",
                    );
                    let _ = self.tctx.unify(&inner, &InfType::Error);
                }
                _ => {
                    self.error(
                        span,
                        format!(
                            "`mod::noop` can only have type `mod int`, `mod rel S`, or `mod First<S>`, found `mod {}`",
                            self.tctx.fmt(&resolved)
                        ),
                    );
                }
            }
        }
    }

    fn check_updater_return_type(
        &mut self,
        uty: &InfType,
        row_fields: &BTreeMap<String, InfType>,
        span: Span,
        op_name: &str,
    ) {
        let resolved_u = self.tctx.deep_resolve(uty);
        if let InfType::Callback { ret, .. } = resolved_u {
            let ret_r = self.tctx.deep_resolve(&ret);
            match ret_r {
                InfType::Record(ret_fields) => {
                    for (col, actual_ty) in &ret_fields {
                        match row_fields.get(col) {
                            Some(exp_ty) => {
                                if let Err(msg) = self.tctx.coerce(actual_ty, exp_ty) {
                                    self.error(span, format!("{op_name} column `{col}`: {msg}"));
                                }
                            }
                            None => {
                                self.error(span, format!("unknown column `{col}` in `{op_name}`"));
                            }
                        }
                    }
                    if ret_fields.len() != row_fields.len() {
                        self.error(
                            span,
                            format!(
                                "`{op_name}` callback must preserve all columns of the target row (use `r {{ col: val }}`)"
                            ),
                        );
                    }
                }
                InfType::Error => {}
                other => {
                    self.error(
                        span,
                        format!(
                            "`{op_name}` callback must return a record update `r {{ ... }}`, found `{}`",
                            self.tctx.fmt(&other)
                        ),
                    );
                }
            }
        }
    }

    fn check_irrefutable_pattern(
        &mut self,
        pat: &Pattern,
        pat_ir: &PatternIr,
        ty: &InfType,
        ctx: &str,
    ) {
        let resolved = self.tctx.resolve(ty);
        if matches!(resolved, InfType::Error) {
            return;
        }
        match (pat_ir, &pat.kind) {
            (PatternIr::Wildcard, PatternKind::Wildcard)
            | (PatternIr::Binding(_), PatternKind::Binding(_)) => {}
            (PatternIr::EnumVariant { .. }, _) => {
                self.error(
                    pat.span,
                    format!("refutable enum variant pattern is not allowed {ctx}"),
                );
            }
            (PatternIr::Literal(lit), _) => {
                if !matches!((lit, &resolved), (Literal::Unit, InfType::Unit)) {
                    self.error(
                        pat.span,
                        format!("refutable literal pattern is not allowed {ctx}"),
                    );
                }
            }
            (PatternIr::Or(_), _) => {
                self.error(pat.span, format!("refutable pattern is not allowed {ctx}"));
            }
            (PatternIr::Tuple(ir_elems), PatternKind::Tuple(ast_elems)) => {
                let inner = match &resolved {
                    InfType::Maybe(_) => {
                        self.error(
                            pat.span,
                            format!(
                                "refutable pattern cannot implicitly unwrap `Maybe` {ctx}; use `match`, `if let`, or `let ... else`"
                            ),
                        );
                        return;
                    }
                    InfType::Tuple(ts) => ts.clone(),
                    _ => return,
                };
                for ((ap, ip), ety) in ast_elems.iter().zip(ir_elems.iter()).zip(inner.iter()) {
                    self.check_irrefutable_pattern(ap, ip, ety, ctx);
                }
            }
            (
                PatternIr::Struct {
                    struct_id,
                    fields: ir_fields,
                },
                PatternKind::StructOrVariant {
                    fields: ast_fields, ..
                },
            ) => {
                let (sid, args, is_mat, rec_fields) = match &resolved {
                    InfType::Maybe(_) => {
                        self.error(
                            pat.span,
                            format!(
                                "refutable pattern cannot implicitly unwrap `Maybe` {ctx}; use `match`, `if let`, or `let ... else`"
                            ),
                        );
                        return;
                    }
                    InfType::Struct { id, args, .. } => (*id, args.clone(), false, None),
                    InfType::Materialized(m) => match self.tctx.resolve(m) {
                        InfType::Struct { id, args, .. } => (id, args, true, None),
                        _ => (*struct_id, Vec::new(), true, None),
                    },
                    InfType::Record(r) => (*struct_id, Vec::new(), false, Some(r.clone())),
                    _ => (*struct_id, Vec::new(), false, None),
                };
                let def_fields = self.structs.get(&sid).map(|d| d.fields.clone());
                for (fname, fip) in ir_fields {
                    let Some(af) = ast_fields.iter().find(|f| &f.name.node == fname) else {
                        continue;
                    };
                    let fty = if let Some(ref rf) = rec_fields {
                        rf.get(fname).cloned().unwrap_or(InfType::Error)
                    } else {
                        def_fields
                            .as_ref()
                            .and_then(|fs| fs.iter().find(|f| &f.name == fname))
                            .map(|sf| {
                                let mut it = InfType::from_core(&sf.ty).substitute_params(&args);
                                if is_mat {
                                    it = self.materialize_inf_type(it);
                                }
                                it
                            })
                            .unwrap_or(InfType::Error)
                    };
                    if let Some(sub) = &af.pattern {
                        self.check_irrefutable_pattern(sub, fip, &fty, ctx);
                    }
                }
            }
            _ => {}
        }
    }

    fn record_pattern_rel_state(&mut self, pat_ir: &PatternIr, val_ir: &ExprIr) {
        match pat_ir {
            PatternIr::Binding(id) => {
                if let Some(row_ty) = self.mod_target_row(val_ir) {
                    self.local_mod_rows.insert(*id, row_ty);
                }
                if self.expr_is_locked(val_ir) {
                    self.locked_locals.insert(*id);
                }
                if let Some(op) = self.unallowed_lock_op(val_ir) {
                    self.unlockable_locals.insert(*id, op);
                }
                if let Some(tbl) = self.expr_table_owner(val_ir) {
                    self.local_tables.insert(*id, tbl);
                }
            }
            PatternIr::Tuple(ps) => match &val_ir.kind {
                ExprIrKind::TupleLit(es) => {
                    for (p, e) in ps.iter().zip(es.iter()) {
                        self.record_pattern_rel_state(p, e);
                    }
                }
                ExprIrKind::Block(b) => {
                    if let Some(t) = &b.tail {
                        self.record_pattern_rel_state(pat_ir, t);
                    }
                }
                ExprIrKind::If {
                    then_block,
                    else_expr,
                    ..
                }
                | ExprIrKind::IfLet {
                    then_block,
                    else_expr,
                    ..
                } => {
                    if let Some(t) = &then_block.tail {
                        self.record_pattern_rel_state(pat_ir, t);
                    }
                    if let Some(e) = else_expr {
                        self.record_pattern_rel_state(pat_ir, e);
                    }
                }
                ExprIrKind::Match { arms, .. } => {
                    for arm in arms {
                        self.record_pattern_rel_state(pat_ir, &arm.body);
                    }
                }
                _ => {}
            },
            PatternIr::Struct { fields, .. } => match &val_ir.kind {
                ExprIrKind::StructLit {
                    fields: efields, ..
                }
                | ExprIrKind::RecordLit(efields) => {
                    for (fname, fpat) in fields {
                        if let Some((_, fexpr)) = efields.iter().find(|(n, _)| n == fname) {
                            self.record_pattern_rel_state(fpat, fexpr);
                        }
                    }
                }
                ExprIrKind::Block(b) => {
                    if let Some(t) = &b.tail {
                        self.record_pattern_rel_state(pat_ir, t);
                    }
                }
                ExprIrKind::If {
                    then_block,
                    else_expr,
                    ..
                }
                | ExprIrKind::IfLet {
                    then_block,
                    else_expr,
                    ..
                } => {
                    if let Some(t) = &then_block.tail {
                        self.record_pattern_rel_state(pat_ir, t);
                    }
                    if let Some(e) = else_expr {
                        self.record_pattern_rel_state(pat_ir, e);
                    }
                }
                ExprIrKind::Match { arms, .. } => {
                    for arm in arms {
                        self.record_pattern_rel_state(pat_ir, &arm.body);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn expr_table_owner(&self, expr: &ExprIr) -> Option<String> {
        match &expr.kind {
            ExprIrKind::Table(name) => Some(name.clone()),
            ExprIrKind::Local(id) => self.local_tables.get(id).cloned(),
            ExprIrKind::First(b)
            | ExprIrKind::One(b)
            | ExprIrKind::Lock { base: b, .. }
            | ExprIrKind::Insert { base: b, .. }
            | ExprIrKind::Update { base: b, .. }
            | ExprIrKind::UpdateFrom { base: b, .. }
            | ExprIrKind::Delete { base: b }
            | ExprIrKind::OnConflict { base: b, .. } => self.expr_table_owner(b),
            ExprIrKind::RelOp { base, op } => match op {
                RelOpIr::Filter { .. }
                | RelOpIr::Sort { .. }
                | RelOpIr::Limit { .. }
                | RelOpIr::Offset { .. }
                | RelOpIr::Distinct
                | RelOpIr::Join {
                    kind: JoinKind::Filter | JoinKind::Exclude,
                    ..
                } => self.expr_table_owner(base),
                _ => None,
            },
            ExprIrKind::TupleAccess { base, index } => match &base.kind {
                ExprIrKind::TupleLit(es) => es.get(*index).and_then(|e| self.expr_table_owner(e)),
                _ => None,
            },
            ExprIrKind::FieldAccess { base, field } => match &base.kind {
                ExprIrKind::StructLit { fields, .. } | ExprIrKind::RecordLit(fields) => fields
                    .iter()
                    .find(|(n, _)| n == field)
                    .and_then(|(_, e)| self.expr_table_owner(e)),
                _ => None,
            },
            ExprIrKind::Block(b) => b.tail.as_deref().and_then(|t| self.expr_table_owner(t)),
            ExprIrKind::If {
                then_block,
                else_expr: Some(else_e),
                ..
            }
            | ExprIrKind::IfLet {
                then_block,
                else_expr: Some(else_e),
                ..
            } => {
                let then_div = block_diverges(then_block);
                let else_div = expr_diverges(else_e);
                match (then_div, else_div) {
                    (false, false) => {
                        let a = then_block
                            .tail
                            .as_deref()
                            .and_then(|t| self.expr_table_owner(t))?;
                        let b = self.expr_table_owner(else_e)?;
                        (a == b).then_some(a)
                    }
                    (false, true) => then_block
                        .tail
                        .as_deref()
                        .and_then(|t| self.expr_table_owner(t)),
                    (true, false) => self.expr_table_owner(else_e),
                    (true, true) => None,
                }
            }
            ExprIrKind::Match { arms, .. } => {
                let mut owner: Option<String> = None;
                for arm in arms {
                    if expr_diverges(&arm.body) {
                        continue;
                    }
                    let o = self.expr_table_owner(&arm.body)?;
                    match &owner {
                        None => owner = Some(o),
                        Some(prev) if prev != &o => return None,
                        _ => {}
                    }
                }
                owner
            }
            _ => None,
        }
    }

    fn inf_type_contains_ptr(&self, ty: &InfType) -> bool {
        fn check_core(
            ty: &Type,
            structs: &HashMap<StructId, StructDef>,
            enums: &HashMap<EnumId, EnumDef>,
            seen_s: &mut HashSet<StructId>,
            seen_e: &mut HashSet<EnumId>,
        ) -> bool {
            match ty {
                Type::Ptr(_) => true,
                Type::Maybe(i)
                | Type::List(i)
                | Type::Rel(i)
                | Type::First(i)
                | Type::One(i)
                | Type::Mod(i) => check_core(i, structs, enums, seen_s, seen_e),
                Type::Tuple(ts) => ts.iter().any(|t| check_core(t, structs, enums, seen_s, seen_e)),
                Type::Record(fs) => fs
                    .fields
                    .values()
                    .any(|t| check_core(t, structs, enums, seen_s, seen_e)),
                Type::Fn { param, ret } | Type::Callback { param, ret } => {
                    check_core(param, structs, enums, seen_s, seen_e)
                        || check_core(ret, structs, enums, seen_s, seen_e)
                }
                Type::Struct { id, args, .. } => {
                    args.iter().any(|t| check_core(t, structs, enums, seen_s, seen_e))
                        || (seen_s.insert(*id)
                            && structs.get(id).is_some_and(|d| {
                                d.fields
                                    .iter()
                                    .any(|f| check_core(&f.ty, structs, enums, seen_s, seen_e))
                            }))
                }
                Type::Enum { id, args, .. } => {
                    args.iter().any(|t| check_core(t, structs, enums, seen_s, seen_e))
                        || (seen_e.insert(*id)
                            && enums.get(id).is_some_and(|d| {
                                d.variants.iter().any(|v| match &v.kind {
                                    EnumVariantKind::Unit => false,
                                    EnumVariantKind::Tuple(ts) => ts
                                        .iter()
                                        .any(|t| check_core(t, structs, enums, seen_s, seen_e)),
                                    EnumVariantKind::Struct(fs) => fs
                                        .iter()
                                        .any(|f| check_core(&f.ty, structs, enums, seen_s, seen_e)),
                                })
                            }))
                }
                Type::Scalar(_) | Type::Unit | Type::TypeParam { .. } => false,
            }
        }
        fn check_inf(
            ty: &InfType,
            structs: &HashMap<StructId, StructDef>,
            enums: &HashMap<EnumId, EnumDef>,
            seen_s: &mut HashSet<StructId>,
            seen_e: &mut HashSet<EnumId>,
        ) -> bool {
            match ty {
                InfType::Ptr(_) => true,
                InfType::Maybe(i)
                | InfType::List(i)
                | InfType::Rel(i)
                | InfType::First(i)
                | InfType::One(i)
                | InfType::Mod(i)
                | InfType::Materialized(i) => check_inf(i, structs, enums, seen_s, seen_e),
                InfType::Tuple(ts) => ts.iter().any(|t| check_inf(t, structs, enums, seen_s, seen_e)),
                InfType::Record(fs) => fs
                    .values()
                    .any(|t| check_inf(t, structs, enums, seen_s, seen_e)),
                InfType::Fn { param, ret } | InfType::Callback { param, ret } => {
                    check_inf(param, structs, enums, seen_s, seen_e)
                        || check_inf(ret, structs, enums, seen_s, seen_e)
                }
                InfType::Struct { id, args, .. } => {
                    args.iter().any(|t| check_inf(t, structs, enums, seen_s, seen_e))
                        || (seen_s.insert(*id)
                            && structs.get(id).is_some_and(|d| {
                                d.fields
                                    .iter()
                                    .any(|f| check_core(&f.ty, structs, enums, seen_s, seen_e))
                            }))
                }
                InfType::Enum { id, args, .. } => {
                    args.iter().any(|t| check_inf(t, structs, enums, seen_s, seen_e))
                        || (seen_e.insert(*id)
                            && enums.get(id).is_some_and(|d| {
                                d.variants.iter().any(|v| match &v.kind {
                                    EnumVariantKind::Unit => false,
                                    EnumVariantKind::Tuple(ts) => ts
                                        .iter()
                                        .any(|t| check_core(t, structs, enums, seen_s, seen_e)),
                                    EnumVariantKind::Struct(fs) => fs
                                        .iter()
                                        .any(|f| check_core(&f.ty, structs, enums, seen_s, seen_e)),
                                })
                            }))
                }
                InfType::Var(_)
                | InfType::Error
                | InfType::Scalar(_)
                | InfType::Unit
                | InfType::TypeParam { .. } => false,
            }
        }
        let mut seen_s = HashSet::new();
        let mut seen_e = HashSet::new();
        check_inf(ty, &self.structs, &self.enums, &mut seen_s, &mut seen_e)
    }

    fn mod_target_row(&mut self, expr: &ExprIr) -> Option<InfType> {
        match &expr.kind {
            ExprIrKind::Insert { base, .. }
            | ExprIrKind::Update { base, .. }
            | ExprIrKind::UpdateFrom { base, .. }
            | ExprIrKind::Delete { base } => match &base.ty {
                Type::Rel(inner) => Some(InfType::from_core(inner)),
                _ => None,
            },
            ExprIrKind::OnConflict { base, .. } => self.mod_target_row(base),
            ExprIrKind::Block(b) => b.tail.as_deref().and_then(|t| self.mod_target_row(t)),
            ExprIrKind::If {
                then_block,
                else_expr: Some(else_e),
                ..
            }
            | ExprIrKind::IfLet {
                then_block,
                else_expr: Some(else_e),
                ..
            } => {
                let a = then_block.tail.as_deref().and_then(|t| self.mod_target_row(t))?;
                let b = self.mod_target_row(else_e)?;
                (self.tctx.deep_resolve(&a) == self.tctx.deep_resolve(&b)).then_some(a)
            }
            ExprIrKind::Match { arms, .. } => {
                let mut target: Option<InfType> = None;
                for arm in arms {
                    if expr_diverges(&arm.body) {
                        continue;
                    }
                    let row = self.mod_target_row(&arm.body)?;
                    match &target {
                        None => target = Some(row),
                        Some(prev) => {
                            if self.tctx.deep_resolve(prev) != self.tctx.deep_resolve(&row) {
                                return None;
                            }
                        }
                    }
                }
                target
            }
            ExprIrKind::Local(id) => self.local_mod_rows.get(id).cloned(),
            _ => None,
        }
    }

    fn expr_is_locked(&self, expr: &ExprIr) -> bool {
        match &expr.kind {
            ExprIrKind::Lock { .. } => true,
            ExprIrKind::Local(id) => self.locked_locals.contains(id),
            ExprIrKind::Block(b) => b.tail.as_deref().is_some_and(|t| self.expr_is_locked(t)),
            ExprIrKind::If {
                then_block,
                else_expr,
                ..
            }
            | ExprIrKind::IfLet {
                then_block,
                else_expr,
                ..
            } => {
                then_block
                    .tail
                    .as_deref()
                    .is_some_and(|t| self.expr_is_locked(t))
                    || else_expr
                        .as_deref()
                        .is_some_and(|e| self.expr_is_locked(e))
            }
            ExprIrKind::Match { arms, .. } => arms.iter().any(|arm| self.expr_is_locked(&arm.body)),
            _ => false,
        }
    }

    fn unallowed_lock_op(&self, expr: &ExprIr) -> Option<&'static str> {
        match &expr.kind {
            ExprIrKind::Local(id) => self.unlockable_locals.get(id).copied(),
            ExprIrKind::First(base) | ExprIrKind::One(base) | ExprIrKind::Lock { base, .. } => {
                self.unallowed_lock_op(base)
            }
            ExprIrKind::RelOp { base, op } => match op {
                RelOpIr::Distinct => Some("distinct"),
                RelOpIr::GroupBy { .. } => Some("group_by"),
                RelOpIr::Aggregate { .. } => Some("aggregate"),
                RelOpIr::Window { .. } => Some("window"),
                RelOpIr::SetOp { .. } => Some("set operations"),
                RelOpIr::Join { kind, right, .. } => match kind {
                    rpcql_core::JoinKind::Left if !self.dialect.capabilities().row_lock_outer_join => {
                        Some("left_join")
                    }
                    rpcql_core::JoinKind::Right if !self.dialect.capabilities().row_lock_outer_join => {
                        Some("right_join")
                    }
                    rpcql_core::JoinKind::Outer if !self.dialect.capabilities().row_lock_outer_join => {
                        Some("outer_join")
                    }
                    rpcql_core::JoinKind::Inner
                    | rpcql_core::JoinKind::Cross
                    | rpcql_core::JoinKind::Left
                    | rpcql_core::JoinKind::Right
                    | rpcql_core::JoinKind::Outer => {
                        self.unallowed_lock_op(base).or_else(|| self.unallowed_lock_op(right))
                    }
                    rpcql_core::JoinKind::Filter | rpcql_core::JoinKind::Exclude => {
                        self.unallowed_lock_op(base)
                    }
                },
                RelOpIr::Sort { .. }
                | RelOpIr::Limit { .. }
                | RelOpIr::Offset { .. }
                | RelOpIr::Filter { .. }
                | RelOpIr::Map { .. } => self.unallowed_lock_op(base),
            },
            ExprIrKind::Block(b) => b.tail.as_deref().and_then(|t| self.unallowed_lock_op(t)),
            ExprIrKind::If {
                then_block,
                else_expr,
                ..
            }
            | ExprIrKind::IfLet {
                then_block,
                else_expr,
                ..
            } => then_block
                .tail
                .as_deref()
                .and_then(|t| self.unallowed_lock_op(t))
                .or_else(|| else_expr.as_deref().and_then(|e| self.unallowed_lock_op(e))),
            ExprIrKind::Match { arms, .. } => arms.iter().find_map(|a| self.unallowed_lock_op(&a.body)),
            _ => None,
        }
    }

    fn check_join(
        &mut self,
        kind: JoinKind,
        left_ir: ExprIr,
        left_ty: &InfType,
        left_span: Span,
        args: &[ast::Expr],
        span: Span,
    ) -> (ExprIr, InfType) {
        let op_name = match kind {
            JoinKind::Inner => "inner_join",
            JoinKind::Left => "left_join",
            JoinKind::Right => "right_join",
            JoinKind::Outer => "outer_join",
            JoinKind::Cross => "cross_join",
            JoinKind::Filter => "filter_join",
            JoinKind::Exclude => "exclude_join",
        };
        let is_cross = kind == JoinKind::Cross;
        let is_exists = matches!(kind, JoinKind::Filter | JoinKind::Exclude);
        if is_exists {
            if args.len() != 2 {
                self.error(
                    span,
                    format!("`{op_name}` expects 2 arguments (other, pred), found {}", args.len()),
                );
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
        } else {
            let expected_range = if is_cross { 1..=2 } else { 2..=3 };
            if !expected_range.contains(&args.len()) {
                self.error(
                    span,
                    format!(
                        "`{op_name}` expects {} to {} arguments, found {}",
                        expected_range.start(),
                        expected_range.end(),
                        args.len()
                    ),
                );
                return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
        }

        let Some(r1) = self.expect_rel_record(left_ty, left_span, op_name) else {
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        };
        let (right_ir, right_ty) = self.check_expr(&args[0], None);
        let Some(r2) = self.expect_rel_record(&right_ty, args[0].span, op_name) else {
            return self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Error, span);
        };

        let pred_expr = if is_cross { None } else { Some(&args[1]) };
        let proj_expr = if is_cross { args.get(1) } else { args.get(2) };

        let join_owners = vec![
            self.expr_table_owner(&left_ir),
            self.expr_table_owner(&right_ir),
        ];
        let pred_ir = if let Some(pe) = pred_expr {
            let exp_pred = InfType::Callback {
                param: Box::new(InfType::Tuple(vec![
                    InfType::Record(r1.clone()),
                    InfType::Record(r2.clone()),
                ])),
                ret: Box::new(InfType::maybe(InfType::bool())),
            };
            self.pending_row_owners = join_owners.clone();
            let (pir, pty) = self.check_expr(pe, Some(&exp_pred));
            self.pending_row_owners.clear();
            self.check_callback_param(&pty, &exp_pred, pe.span, op_name);
            self.check_callback_returns_bool3(&pty, pe.span, op_name);
            Some(Box::new(pir))
        } else {
            None
        };

        if is_exists {
            return self.make_expr(
                ExprIrKind::RelOp {
                    base: Box::new(left_ir),
                    op: RelOpIr::Join {
                        kind,
                        right: Box::new(right_ir),
                        pred: pred_ir,
                        proj: None,
                        merged_keys: Vec::new(),
                    },
                },
                InfType::rel(InfType::Record(r1)),
                span,
            );
        }

        let l_fields = match kind {
            JoinKind::Right | JoinKind::Outer => nullable_fields(&r1),
            _ => r1.clone(),
        };
        let u_fields = match kind {
            JoinKind::Left | JoinKind::Outer => nullable_fields(&r2),
            _ => r2.clone(),
        };

        if let Some(proj_e) = proj_expr {
            let ret_var = self.tctx.fresh_var();
            let exp_proj = InfType::Callback {
                param: Box::new(InfType::Tuple(vec![
                    InfType::Record(l_fields),
                    InfType::Record(u_fields),
                ])),
                ret: Box::new(ret_var),
            };
            self.pending_row_owners = join_owners;
            let (pir, pty) = self.check_expr(proj_e, Some(&exp_proj));
            self.pending_row_owners.clear();
            self.check_callback_param(&pty, &exp_proj, proj_e.span, op_name);
            let out_row = self.extract_callback_record_ret(&pty, proj_e.span, op_name);
            self.make_expr(
                ExprIrKind::RelOp {
                    base: Box::new(left_ir),
                    op: RelOpIr::Join {
                        kind,
                        right: Box::new(right_ir),
                        pred: pred_ir,
                        proj: Some(Box::new(pir)),
                        merged_keys: Vec::new(),
                    },
                },
                InfType::rel(out_row),
                span,
            )
        } else {
            // Default flat merge with same-name equi-join auto-merging.
            let mut merged: BTreeMap<String, InfType> = BTreeMap::new();
            if let Some(pe) = pred_expr {
                if let ast::ExprKind::QueryCallback(cb) = &pe.kind {
                    let keys = self.extract_equi_join_keys(cb, &r1, &r2);
                    for (fname, base_ty, r1_maybe, r2_maybe) in keys {
                        let mty = match kind {
                            JoinKind::Inner => base_ty,
                            JoinKind::Left => r1[&fname].clone(),
                            JoinKind::Right => r2[&fname].clone(),
                            JoinKind::Outer => {
                                if !r1_maybe && !r2_maybe {
                                    base_ty
                                } else {
                                    InfType::maybe(base_ty)
                                }
                            }
                            JoinKind::Cross | JoinKind::Filter | JoinKind::Exclude => continue,
                        };
                        merged.insert(fname, mty);
                    }
                }
            }

            let non_inline_pred =
                pred_expr.is_some_and(|pe| !matches!(pe.kind, ast::ExprKind::QueryCallback(_)));
            for k in r1.keys() {
                if r2.contains_key(k) && !merged.contains_key(k) {
                    let msg = if non_inline_pred {
                        format!(
                            "duplicate field `{k}` in `{op_name}`; automatic merging of overlapping same-name key columns only applies to inline `\\(l, r) -> ...` predicates; pass a 3rd projection callback `\\(l, r) -> {{ ... }}` or inline the predicate"
                        )
                    } else {
                        format!(
                            "duplicate field `{k}` in `{op_name}`; rename with `map`, pass a projection callback, or join directly on `r1.{k} == r2.{k}`"
                        )
                    };
                    self.error(span, msg);
                }
            }

            let mut out = BTreeMap::new();
            for (k, v) in &l_fields {
                if !merged.contains_key(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in &u_fields {
                if !merged.contains_key(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
            for (k, v) in &merged {
                out.insert(k.clone(), v.clone());
            }

            let merged_ir = merged
                .iter()
                .map(|(k, v)| (k.clone(), self.encode_type(v, span)))
                .collect();

            self.make_expr(
                ExprIrKind::RelOp {
                    base: Box::new(left_ir),
                    op: RelOpIr::Join {
                        kind,
                        right: Box::new(right_ir),
                        pred: pred_ir,
                        proj: None,
                        merged_keys: merged_ir,
                    },
                },
                InfType::rel(InfType::Record(out)),
                span,
            )
        }
    }

    fn extract_equi_join_keys(
        &mut self,
        cb: &ast::QueryCallback,
        r1: &BTreeMap<String, InfType>,
        r2: &BTreeMap<String, InfType>,
    ) -> Vec<(String, InfType, bool, bool)> {
        let PatternKind::Tuple(elems) = &cb.pattern.kind else {
            return Vec::new();
        };
        if elems.len() != 2 {
            return Vec::new();
        }
        let (PatternKind::Binding(p1), PatternKind::Binding(p2)) = (&elems[0].kind, &elems[1].kind) else {
            return Vec::new();
        };
        if p1.node == p2.node {
            return Vec::new();
        }
        let mut conjuncts = Vec::new();
        collect_q_conjuncts(&cb.body, &mut conjuncts);
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for c in conjuncts {
            let QExprKind::Binary {
                op: BinOp::Eq,
                left,
                right,
            } = &c.kind
            else {
                continue;
            };
            let (Some((a, f1)), Some((b, f2))) = (as_ident_field(left), as_ident_field(right)) else {
                continue;
            };
            if f1 != f2 || !((a == p1.node && b == p2.node) || (a == p2.node && b == p1.node)) {
                continue;
            }
            if !seen.insert(f1.to_string()) {
                continue;
            }
            let (Some(t1), Some(t2)) = (r1.get(f1), r2.get(f1)) else {
                continue;
            };
            let (m1, b1) = unwrap_inf_maybe(&mut self.tctx, t1);
            let (m2, b2) = unwrap_inf_maybe(&mut self.tctx, t2);
            if b1 == b2 && !matches!(b1, InfType::Error | InfType::Var(_)) {
                out.push((f1.to_string(), b1, m1, m2));
            }
        }
        out
    }

    fn check_callback_param(&mut self, actual: &InfType, expected: &InfType, span: Span, op: &str) {
        if let (InfType::Callback { param: ap, .. }, InfType::Callback { param: ep, .. }) =
            (self.tctx.resolve(actual), self.tctx.resolve(expected))
        {
            if let Err(msg) = self.tctx.unify(&ap, &ep) {
                self.error(span, format!("`{op}` callback parameter mismatch: {msg}"));
            }
        }
    }

    fn check_callback_returns_bool3(&mut self, cb_ty: &InfType, span: Span, op: &str) {
        let r = self.tctx.resolve(cb_ty);
        match r {
            InfType::Callback { ret, .. } => {
                let (is_maybe, inner) = unwrap_inf_maybe(&mut self.tctx, &ret);
                if !is_maybe && !self.resolving_pending_ops && self.is_deferred_var(&inner) {
                    self.pending_bool3_checks.push((
                        (*ret).clone(),
                        span,
                        format!("`{op}` predicate must return `bool` or `Maybe<bool>`"),
                    ));
                    return;
                }
                if !matches!(inner, InfType::Scalar(ref s) if s.as_str() == "bool")
                    && !matches!(inner, InfType::Error)
                    && self.tctx.unify(&inner, &InfType::bool()).is_err()
                {
                    self.error(
                        span,
                        format!(
                            "`{op}` predicate must return `bool` or `Maybe<bool>`, found `{}`",
                            self.tctx.fmt(&ret)
                        ),
                    );
                }
            }
            InfType::Error => {}
            other => {
                self.error(
                    span,
                    format!("`{op}` expects a query callback `\\... -> bool`, found `{}`", self.tctx.fmt(&other)),
                );
            }
        }
    }

    fn extract_callback_record_ret(&mut self, cb_ty: &InfType, span: Span, op: &str) -> InfType {
        let r = self.tctx.resolve(cb_ty);
        match r {
            InfType::Callback { ret, .. } => {
                let rr = self.tctx.deep_resolve(&ret);
                match rr {
                    InfType::Record(_) | InfType::Error => rr,
                    other => {
                        self.error(
                            span,
                            format!("`{op}` projection must return a record type, found `{}`", self.tctx.fmt(&other)),
                        );
                        InfType::Error
                    }
                }
            }
            InfType::Error => InfType::Error,
            other => {
                self.error(span, format!("`{op}` expects a query callback, found `{}`", self.tctx.fmt(&other)));
                InfType::Error
            }
        }
    }

    // ---- Query Callbacks & Expressions ----

    fn check_query_callback(
        &mut self,
        cb: &ast::QueryCallback,
        exp_param: Option<InfType>,
        exp_ret: Option<InfType>,
        agg_ctx: Option<AggCtx>,
    ) -> (QueryCallbackIr, InfType) {
        let param_ty = if let Some(ann) = &cb.ty {
            let t = self.resolve_type_expr(ann);
            if let Some(ep) = &exp_param {
                if let Err(msg) = self.tctx.unify(&t, ep) {
                    self.error(ann.span, msg);
                }
            }
            t
        } else {
            exp_param.unwrap_or_else(|| self.tctx.fresh_var())
        };

        let row_owners_in = std::mem::take(&mut self.pending_row_owners);
        let mut qctx = QueryCtx {
            rows: HashMap::new(),
            row_owners: HashMap::new(),
            captures: Vec::new(),
            agg_ctx,
        };
        let param_ir = self.bind_query_param(&cb.pattern, &param_ty, &mut qctx);
        match &param_ir {
            QueryParamIr::Row(rid) => {
                if let Some(Some(owner)) = row_owners_in.first() {
                    qctx.row_owners.insert(*rid, owner.clone());
                }
            }
            QueryParamIr::Tuple(rids) => {
                for (rid, owner_opt) in rids.iter().zip(row_owners_in.iter()) {
                    if let Some(owner) = owner_opt {
                        qctx.row_owners.insert(*rid, owner.clone());
                    }
                }
            }
            QueryParamIr::Wildcard => {}
        }
        let (body_ir, body_ty) = self.check_qexpr(&cb.body, &mut qctx, exp_ret.as_ref());
        let enc_param = self.encode_type(&param_ty, cb.span);
        let cb_ty = InfType::Callback {
            param: Box::new(param_ty),
            ret: Box::new(body_ty),
        };
        (
            QueryCallbackIr {
                param: param_ir,
                param_type: enc_param,
                body: body_ir,
                captures: qctx.captures,
            },
            cb_ty,
        )
    }

    fn bind_query_param(&mut self, pat: &Pattern, ty: &InfType, qctx: &mut QueryCtx) -> QueryParamIr {
        let r = self.tctx.resolve(ty);
        match &pat.kind {
            PatternKind::Wildcard | PatternKind::Literal(Literal::Unit) => QueryParamIr::Wildcard,
            PatternKind::Binding(ident) => {
                let rid = self.fresh_row_id();
                if let Some(sem) = &mut self.semantics {
                    self.row_spans.insert(rid, ident.span);
                    sem.record_expr_type(ident.span, r.clone());
                    sem.record_definition(
                        ident.span,
                        Symbol {
                            name: ident.node.clone(),
                            kind: SymbolKind::RowParam,
                            def_span: Some(ident.span),
                            owner: None,
                            doc: None,
                            module: mod_opt(&self.current_module),
                        },
                    );
                }
                qctx.rows.insert(ident.node.clone(), (rid, r));
                QueryParamIr::Row(rid)
            }
            PatternKind::Tuple(elems) => {
                let elem_tys = match &r {
                    InfType::Tuple(ts) if ts.len() == elems.len() => ts.clone(),
                    InfType::Var(_) => {
                        let ts: Vec<InfType> = elems.iter().map(|_| self.tctx.fresh_var()).collect();
                        let _ = self.tctx.unify(&r, &InfType::Tuple(ts.clone()));
                        ts
                    }
                    InfType::Error => vec![InfType::Error; elems.len()],
                    other => {
                        self.error(
                            pat.span,
                            format!("expected {}-tuple callback parameter, found `{}`", elems.len(), self.tctx.fmt(other)),
                        );
                        vec![InfType::Error; elems.len()]
                    }
                };
                let mut rids = Vec::new();
                let mut seen_names = HashSet::new();
                for (e, et) in elems.iter().zip(elem_tys.iter()) {
                    let rid = self.fresh_row_id();
                    match &e.kind {
                        PatternKind::Binding(ident) => {
                            if !seen_names.insert(ident.node.clone()) {
                                self.error(
                                    ident.span,
                                    format!("duplicate parameter `{}` in callback pattern", ident.node),
                                );
                            }
                            if let Some(sem) = &mut self.semantics {
                                self.row_spans.insert(rid, ident.span);
                                sem.record_expr_type(ident.span, et.clone());
                                sem.record_definition(
                                    ident.span,
                                    Symbol {
                                        name: ident.node.clone(),
                                        kind: SymbolKind::RowParam,
                                        def_span: Some(ident.span),
                                        owner: None,
                                        doc: None,
                                        module: mod_opt(&self.current_module),
                                    },
                                );
                            }
                            qctx.rows.insert(ident.node.clone(), (rid, et.clone()));
                        }
                        PatternKind::Wildcard => {}
                        _ => {
                            self.error(e.span, "nested patterns are not supported in query callback parameters");
                        }
                    }
                    rids.push(rid);
                }
                QueryParamIr::Tuple(rids)
            }
            _ => {
                self.error(pat.span, "struct/refutable patterns are not supported in query callback parameters");
                QueryParamIr::Wildcard
            }
        }
    }

    fn make_scalar(&mut self, kind: ScalarIrKind, ty: InfType, span: Span) -> (ScalarIr, InfType) {
        let encoded = self.encode_type(&ty, span);
        if let Some(sem) = &mut self.semantics {
            sem.record_expr_type(span, ty.clone());
        }
        (ScalarIr { kind, ty: encoded }, ty)
    }

    fn record_capture(
        &mut self,
        qctx: &mut QueryCtx,
        local: LocalId,
        path: Vec<PathStep>,
        kind: CaptureKind,
        ty: &InfType,
        span: Span,
    ) -> u32 {
        if let Some(existing) = qctx
            .captures
            .iter()
            .find(|c| c.local == local && c.path == path && c.kind == kind)
        {
            return existing.index;
        }
        let idx = qctx.captures.len() as u32;
        let enc = self.encode_type(ty, span);
        qctx.captures.push(CaptureIr {
            index: idx,
            local,
            path,
            kind,
            ty: enc,
        });
        idx
    }

    fn try_extract_script_path<'b>(&self, expr: &'b QExpr, qctx: &QueryCtx) -> Option<(&'b Ident, Vec<QPathStep>)> {
        let mut steps = Vec::new();
        let mut cur = expr;
        loop {
            match &cur.kind {
                QExprKind::FieldAccess { base, field } => {
                    steps.push(QPathStep::Field(field.clone()));
                    cur = base;
                }
                QExprKind::TupleAccess {
                    base,
                    index,
                    index_span,
                } => {
                    steps.push(QPathStep::TupleIndex(*index, *index_span));
                    cur = base;
                }
                QExprKind::Deref(base) => {
                    steps.push(QPathStep::Deref);
                    cur = base;
                }
                QExprKind::Ident(ident) => {
                    if qctx.rows.contains_key(&ident.node) {
                        return None;
                    }
                    steps.reverse();
                    return Some((ident, steps));
                }
                _ => return None,
            }
        }
    }

    fn resolve_script_path(
        &mut self,
        base: &Ident,
        steps: &[QPathStep],
        qctx: &mut QueryCtx,
        span: Span,
    ) -> Option<(LocalId, Vec<PathStep>, InfType)> {
        let _ = qctx;
        let Some((sidx, entry)) = self.lookup_value(&base.node) else {
            self.error(base.span, format!("unknown identifier `{}`", base.node));
            return None;
        };
        let (local, mut cur_ty) = match entry {
            ValueEntry::Local { id, ty, .. } => {
                self.note_lambda_capture(sidx, id);
                if let Some(sem) = &mut self.semantics {
                    sem.record_expr_type(base.span, ty.clone());
                    sem.record_resolution(
                        base.span,
                        Symbol {
                            name: base.node.clone(),
                            kind: SymbolKind::Local,
                            def_span: self.local_spans.get(&id).copied(),
                            owner: None,
                            doc: None,
                            module: mod_opt(&self.current_module),
                        },
                    );
                }
                (id, ty)
            }
            ValueEntry::Table(_) => {
                self.error(span, format!("cannot reference table `{}` directly inside a query expression", base.node));
                return None;
            }
        };
        let mut path_steps = Vec::new();
        for step in steps {
            match step {
                QPathStep::Deref => {
                    let r = self.tctx.resolve(&cur_ty);
                    cur_ty = match r {
                        InfType::Ptr(inner) => (*inner).clone(),
                        InfType::Error => InfType::Error,
                        other => {
                            self.error(
                                span,
                                format!("cannot dereference non-pointer type `{}`", self.tctx.fmt(&other)),
                            );
                            InfType::Error
                        }
                    };
                    path_steps.push(PathStep::Deref);
                }
                QPathStep::Field(f) => {
                    while let InfType::Ptr(inner) = self.tctx.resolve(&cur_ty) {
                        cur_ty = (*inner).clone();
                        path_steps.push(PathStep::Deref);
                    }
                    if f.node.is_empty() {
                        if let Some(sem) = &mut self.semantics {
                            let resolved = self.tctx.resolve(&cur_ty);
                            sem.record_dot_completion(f.span, resolved, true);
                        }
                        return None;
                    }
                    cur_ty = self.resolve_struct_field(&cur_ty, f);
                    path_steps.push(PathStep::Field(f.node.clone()));
                }
                QPathStep::TupleIndex(idx, ispan) => {
                    while let InfType::Ptr(inner) = self.tctx.resolve(&cur_ty) {
                        cur_ty = (*inner).clone();
                        path_steps.push(PathStep::Deref);
                    }
                    let r = self.tctx.resolve(&cur_ty);
                    cur_ty = match r {
                        InfType::Tuple(ts) if *idx < ts.len() => ts[*idx].clone(),
                        InfType::Error => InfType::Error,
                        other => {
                            self.error(*ispan, format!("invalid tuple index {idx} on `{}`", self.tctx.fmt(&other)));
                            InfType::Error
                        }
                    };
                    path_steps.push(PathStep::TupleIndex(*idx));
                }
            }
        }
        Some((local, path_steps, cur_ty))
    }

    fn check_qexpr(
        &mut self,
        expr: &QExpr,
        qctx: &mut QueryCtx,
        expected: Option<&InfType>,
    ) -> (ScalarIr, InfType) {
        let span = expr.span;
        // Check if this is a captured script variable path (e.g. `opts.min_age` or `x`).
        if let Some((base, steps)) = self.try_extract_script_path(expr, qctx) {
            if let Some((local, path, ty)) = self.resolve_script_path(base, &steps, qctx, span) {
                let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &ty);
                if matches!(inner, InfType::Var(_)) {
                    self.pending_capture_checks.push((ty.clone(), span));
                } else if !matches!(inner, InfType::Scalar(_) | InfType::Error) {
                    self.error(
                        span,
                        format!(
                            "cannot capture value of type `{}` inside a query expression (only scalars and `Maybe<scalar>` may be captured as values)",
                            self.tctx.fmt(&ty)
                        ),
                    );
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                let cap_idx = self.record_capture(qctx, local, path, CaptureKind::Scalar, &ty, span);
                return self.make_scalar(ScalarIrKind::Capture(cap_idx), ty, span);
            }
            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
        }

        match &expr.kind {
            QExprKind::Literal(lit) => {
                let ty = match lit {
                    Literal::Unit => InfType::Unit,
                    Literal::Bool(_) => InfType::bool(),
                    Literal::Int(_) => InfType::Scalar(self.dialect.int_literal_type()),
                    Literal::Float(_) => InfType::Scalar(self.dialect.float_literal_type()),
                    Literal::String(_) => InfType::Scalar(self.dialect.string_literal_type()),
                    Literal::Unknown => InfType::maybe(self.tctx.fresh_var()),
                };
                self.make_scalar(ScalarIrKind::Literal(lit.clone()), ty, span)
            }
            QExprKind::Ident(ident) => {
                if let Some((rid, ty)) = qctx.rows.get(&ident.node).cloned() {
                    // Reject using bare row `r` at group level if it contains non-key fields.
                    if let Some(AggCtx::GroupLevel { keys }) = &qctx.agg_ctx {
                        if let InfType::Record(fs) = self.tctx.deep_resolve(&ty) {
                            for k in fs.keys() {
                                if !keys.contains(k) {
                                    self.error(
                                        ident.span,
                                        format!(
                                            "cannot reference row `{}` directly at group level because field `{k}` is not a grouping key",
                                            ident.node
                                        ),
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(sem) = &mut self.semantics {
                        sem.record_resolution(
                            ident.span,
                            Symbol {
                                name: ident.node.clone(),
                                kind: SymbolKind::RowParam,
                                def_span: self.row_spans.get(&rid).copied(),
                                owner: None,
                                doc: None,
                                module: mod_opt(&self.current_module),
                            },
                        );
                    }
                    self.make_scalar(ScalarIrKind::Row(rid), ty, span)
                } else {
                    self.error(ident.span, format!("unknown identifier `{}`", ident.node));
                    self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
                }
            }
            QExprKind::FieldAccess { base, field } => {
                if let QExprKind::Ident(rident) = &base.kind {
                    if let Some((rid, rty)) = qctx.rows.get(&rident.node).cloned() {
                        if let Some(sem) = &mut self.semantics {
                            sem.record_expr_type(rident.span, rty.clone());
                            sem.record_resolution(
                                rident.span,
                                Symbol {
                                    name: rident.node.clone(),
                                    kind: SymbolKind::RowParam,
                                    def_span: self.row_spans.get(&rid).copied(),
                                    owner: None,
                                    doc: None,
                                    module: mod_opt(&self.current_module),
                                },
                            );
                        }
                        let rr = self.tctx.deep_resolve(&rty);
                        if field.node.is_empty() {
                            if let Some(sem) = &mut self.semantics {
                                sem.record_dot_completion(field.span, rr, true);
                            }
                            return self.make_scalar(
                                ScalarIrKind::Literal(Literal::Unit),
                                InfType::Error,
                                span,
                            );
                        }
                        let fty = match rr {
                            InfType::Record(fs) => match fs.get(&field.node) {
                                Some(t) => {
                                    if let Some(sem) = &mut self.semantics {
                                        sem.record_expr_type(field.span, t.clone());
                                        sem.record_resolution(
                                            field.span,
                                            Symbol {
                                                name: field.node.clone(),
                                                kind: SymbolKind::Column,
                                                def_span: None,
                                                owner: qctx.row_owners.get(&rid).cloned(),
                                                doc: None,
                                                module: None,
                                            },
                                        );
                                    }
                                    t.clone()
                                }
                                None => {
                                    self.error(field.span, format!("unknown field `{}` on record `{}`", field.node, rident.node));
                                    InfType::Error
                                }
                            },
                            InfType::Var(_) => {
                                let fv = self.fresh_deferred_var();
                                self.pending_field_checks
                                    .push((rty.clone(), field.clone(), fv.clone()));
                                fv
                            }
                            InfType::Error => InfType::Error,
                            other => {
                                self.error(field.span, format!("field access `.{}` requires a record, found `{}`", field.node, self.tctx.fmt(&other)));
                                InfType::Error
                            }
                        };
                        if let Some(AggCtx::GroupLevel { keys }) = &qctx.agg_ctx {
                            if !keys.contains(&field.node) {
                                self.error(
                                    field.span,
                                    format!(
                                        "non-grouping field `{}` must appear inside an aggregate function",
                                        field.node
                                    ),
                                );
                            }
                        }
                        return self.make_scalar(
                            ScalarIrKind::Col {
                                row: rid,
                                field: field.node.clone(),
                            },
                            fty,
                            span,
                        );
                    }
                }
                if matches!(base.kind, QExprKind::TupleAccess { .. }) {
                    let (bir, bty) = self.check_qexpr(base, qctx, None);
                    let rr = self.tctx.deep_resolve(&bty);
                    if field.node.is_empty() {
                        if let Some(sem) = &mut self.semantics {
                            sem.record_dot_completion(field.span, rr, true);
                        }
                        return self.make_scalar(
                            ScalarIrKind::Literal(Literal::Unit),
                            InfType::Error,
                            span,
                        );
                    }
                    let fty = match rr {
                        InfType::Record(fs) => match fs.get(&field.node) {
                            Some(t) => t.clone(),
                            None => {
                                self.error(
                                    field.span,
                                    format!("unknown field `{}` on record", field.node),
                                );
                                InfType::Error
                            }
                        },
                        InfType::Var(_) => {
                            let fv = self.fresh_deferred_var();
                            self.pending_field_checks
                                .push((bty, field.clone(), fv.clone()));
                            fv
                        }
                        InfType::Error => InfType::Error,
                        other => {
                            self.error(
                                field.span,
                                format!(
                                    "field access `.{}` requires a record, found `{}`",
                                    field.node,
                                    self.tctx.fmt(&other)
                                ),
                            );
                            InfType::Error
                        }
                    };
                    return self.make_scalar(
                        ScalarIrKind::Field {
                            expr: Box::new(bir),
                            field: field.node.clone(),
                        },
                        fty,
                        span,
                    );
                }
                self.error(span, "field access inside a query expression must target a row parameter or captured script struct");
                self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
            }
            QExprKind::TupleAccess {
                base,
                index,
                index_span,
            } => {
                let (bir, bty) = self.check_qexpr(base, qctx, None);
                let rr = self.tctx.deep_resolve(&bty);
                match rr {
                    InfType::Tuple(ts) if *index < ts.len() => self.make_scalar(
                        ScalarIrKind::TupleIndex {
                            expr: Box::new(bir),
                            index: *index,
                        },
                        ts[*index].clone(),
                        span,
                    ),
                    InfType::Tuple(_) => {
                        self.error(
                            *index_span,
                            format!(
                                "invalid tuple index {index} on `{}`",
                                self.tctx.fmt(&bty)
                            ),
                        );
                        self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
                    }
                    InfType::Var(_) => {
                        let ev = self.fresh_deferred_var();
                        self.pending_tuple_checks
                            .push((bty, *index, *index_span, ev.clone()));
                        self.make_scalar(
                            ScalarIrKind::TupleIndex {
                                expr: Box::new(bir),
                                index: *index,
                            },
                            ev,
                            span,
                        )
                    }
                    InfType::Error => {
                        self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
                    }
                    _ => {
                        self.error(
                            span,
                            "tuple indexing inside a query expression requires a tuple row parameter or captured script tuple",
                        );
                        self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
                    }
                }
            }
            QExprKind::Ascribe { expr: inner, ty } => {
                let target = self.resolve_type_expr(ty);
                let (ir, ity) = self.check_qexpr(inner, qctx, Some(&target));
                if let Err(msg) = self.tctx.coerce(&ity, &target) {
                    self.error(span, msg);
                }
                self.make_scalar(ir.kind, target, span)
            }
            QExprKind::Deref(_) => {
                self.error(span, "dereference `*` inside a query expression is only allowed on captured script pointers");
                self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
            }
            QExprKind::Unary { op, expr: inner } => {
                let (iir, ity) = self.check_qexpr(inner, qctx, None);
                let rty = self.check_unop(*op, &ity, span);
                self.make_scalar(
                    ScalarIrKind::Unary {
                        op: *op,
                        expr: Box::new(iir),
                    },
                    rty,
                    span,
                )
            }
            QExprKind::Binary { op, left, right } => {
                let (lir, lty) = self.check_qexpr(left, qctx, None);
                let (rir, rty) = self.check_qexpr(right, qctx, None);
                let out_ty = self.check_binop(*op, &lty, &rty, span, true);
                self.make_scalar(
                    ScalarIrKind::Binary {
                        op: *op,
                        left: Box::new(lir),
                        right: Box::new(rir),
                    },
                    out_ty,
                    span,
                )
            }
            QExprKind::In { expr: inner, rhs } => {
                let (iir, ity) = self.check_qexpr(inner, qctx, None);
                match rhs {
                    QInRhs::List(items) => {
                        let mut elem_ty = self.tctx.fresh_var();
                        let mut item_irs = Vec::new();
                        for it in items {
                            let (ir, ty) = self.check_qexpr(it, qctx, None);
                            match self.tctx.unify_branches(&elem_ty, &ty) {
                                Ok(t) => elem_ty = t,
                                Err(msg) => self.error(it.span, msg),
                            }
                            item_irs.push(ir);
                        }
                        let out_ty = self.check_in_types(&ity, &elem_ty, span);
                        self.make_scalar(
                            ScalarIrKind::InList {
                                expr: Box::new(iir),
                                items: item_irs,
                            },
                            out_ty,
                            span,
                        )
                    }
                    QInRhs::Path { base, steps } => {
                        let Some((local, path, lty)) = self.resolve_script_path(base, steps, qctx, span) else {
                            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                        };
                        let rl = self.tctx.resolve(&lty);
                        let elem_ty = match &rl {
                            InfType::List(e) => self.tctx.resolve(e),
                            InfType::Error => InfType::Error,
                            other => {
                                self.error(
                                    span,
                                    format!("right-hand side of `in` must be a `List<T>`, found `{}`", self.tctx.fmt(other)),
                                );
                                InfType::Error
                            }
                        };
                        let out_ty = self.check_in_types(&ity, &elem_ty, span);
                        let cap_idx = self.record_capture(qctx, local, path, CaptureKind::List, &rl, span);
                        self.make_scalar(
                            ScalarIrKind::InCapture {
                                expr: Box::new(iir),
                                capture: cap_idx,
                            },
                            out_ty,
                            span,
                        )
                    }
                }
            }
            QExprKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let (cir, cty) = self.check_qexpr(cond, qctx, None);
                let (c_maybe, cinner) = unwrap_inf_maybe(&mut self.tctx, &cty);
                if !c_maybe && !self.resolving_pending_ops && self.is_deferred_var(&cinner) {
                    self.pending_bool3_checks.push((
                        cty.clone(),
                        cond.span,
                        "`if` condition in query expression must be `bool` or `Maybe<bool>`"
                            .to_string(),
                    ));
                } else if !matches!(cinner, InfType::Scalar(ref s) if s.as_str() == "bool")
                    && !matches!(cinner, InfType::Error)
                    && self.tctx.unify(&cinner, &InfType::bool()).is_err()
                {
                    self.error(
                        cond.span,
                        format!(
                            "`if` condition in query expression must be `bool` or `Maybe<bool>`, found `{}`",
                            self.tctx.fmt(&cty)
                        ),
                    );
                }
                let (tir, tty) = self.check_qexpr(then_expr, qctx, expected);
                let (eir, ety) = self.check_qexpr(else_expr, qctx, expected);
                let out_ty = match self.tctx.unify_branches(&tty, &ety) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.error(span, msg);
                        InfType::Error
                    }
                };
                self.make_scalar(
                    ScalarIrKind::If {
                        cond: Box::new(cir),
                        then_expr: Box::new(tir),
                        else_expr: Box::new(eir),
                    },
                    out_ty,
                    span,
                )
            }
            QExprKind::RecordLit(items) => {
                let mut fields = BTreeMap::new();
                let mut irs = Vec::new();
                for it in items {
                    match it {
                        ast::RecordLitItem::Assign { name, value } => {
                            if fields.contains_key(&name.node) {
                                self.error(name.span, format!("duplicate field `{}` in record literal", name.node));
                            }
                            let (vir, vty) = self.check_qexpr(value, qctx, None);
                            self.check_column_type(&vty, value.span);
                            fields.insert(name.node.clone(), vty);
                            irs.push((name.node.clone(), vir));
                        }
                        ast::RecordLitItem::Shorthand { base, field } => {
                            if fields.contains_key(&field.node) {
                                self.error(field.span, format!("duplicate field `{}` in record literal", field.node));
                            }
                            let synth = QExpr {
                                kind: QExprKind::FieldAccess {
                                    base: Box::new(QExpr {
                                        kind: QExprKind::Ident(base.clone()),
                                        span: base.span,
                                    }),
                                    field: field.clone(),
                                },
                                span: base.span.merge(field.span),
                            };
                            let (vir, vty) = self.check_qexpr(&synth, qctx, None);
                            self.check_column_type(&vty, synth.span);
                            fields.insert(field.node.clone(), vty);
                            irs.push((field.node.clone(), vir));
                        }
                        ast::RecordLitItem::BareShorthand(ident) => {
                            if fields.contains_key(&ident.node) {
                                self.error(ident.span, format!("duplicate field `{}` in record literal", ident.node));
                            }
                            let synth = QExpr {
                                kind: QExprKind::Ident(ident.clone()),
                                span: ident.span,
                            };
                            let (vir, vty) = self.check_qexpr(&synth, qctx, None);
                            self.check_column_type(&vty, synth.span);
                            fields.insert(ident.node.clone(), vty);
                            irs.push((ident.node.clone(), vir));
                        }
                    }
                }
                self.make_scalar(ScalarIrKind::RecordLit(irs), InfType::Record(fields), span)
            }
            QExprKind::RecordUpdate { base, clauses } => {
                // Temporarily bypass group-level bare-row error so `r { -non_key }` is checked against *retained* fields.
                let (bir, base_ty, base_is_row_param) = match (&base.kind, &qctx.agg_ctx) {
                    (QExprKind::Ident(rident), Some(AggCtx::GroupLevel { .. })) => {
                        if let Some((rid, rty)) = qctx.rows.get(&rident.node).cloned() {
                            let (s, t) = self.make_scalar(ScalarIrKind::Row(rid), rty, base.span);
                            (s, t, true)
                        } else {
                            let (s, t) = self.check_qexpr(base, qctx, None);
                            (s, t, false)
                        }
                    }
                    _ => {
                        let (s, t) = self.check_qexpr(base, qctx, None);
                        (s, t, false)
                    }
                };
                let resolved = self.tctx.deep_resolve(&base_ty);
                let base_fields = match resolved {
                    InfType::Record(fs) => fs,
                    InfType::Error => {
                        return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    other => {
                        self.error(base.span, format!("record update requires a record, found `{}`", self.tctx.fmt(&other)));
                        return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                };

                let mut assigns_ty = Vec::new();
                let mut assigns_ir = Vec::new();
                let mut removes = Vec::new();
                let mut renames = Vec::new();
                let mut removed_names = HashSet::new();
                let mut renamed_from = HashSet::new();
                let mut assigned_names = HashSet::new();

                for c in clauses {
                    match c {
                        ast::RecordUpdateClause::Assign { name, value } => {
                            let (vir, vty) = self.check_qexpr(value, qctx, None);
                            self.check_column_type(&vty, value.span);
                            assigned_names.insert(name.node.clone());
                            assigns_ty.push((name.clone(), vty));
                            assigns_ir.push((name.node.clone(), vir));
                        }
                        ast::RecordUpdateClause::Shorthand { base: sb, field } => {
                            let synth = QExpr {
                                kind: QExprKind::FieldAccess {
                                    base: Box::new(QExpr {
                                        kind: QExprKind::Ident(sb.clone()),
                                        span: sb.span,
                                    }),
                                    field: field.clone(),
                                },
                                span: sb.span.merge(field.span),
                            };
                            let (vir, vty) = self.check_qexpr(&synth, qctx, None);
                            self.check_column_type(&vty, synth.span);
                            assigned_names.insert(field.node.clone());
                            assigns_ty.push((field.clone(), vty));
                            assigns_ir.push((field.node.clone(), vir));
                        }
                        ast::RecordUpdateClause::Remove(name) => {
                            removed_names.insert(name.node.clone());
                            removes.push(name.clone());
                        }
                        ast::RecordUpdateClause::Rename { from, to } => {
                            renamed_from.insert(from.node.clone());
                            renames.push((from.clone(), to.clone()));
                        }
                    }
                }

                // When directly updating a bare row parameter at group level, every retained or
                // renamed-from field must be a grouping key (even if the old name is reassigned).
                if base_is_row_param
                    && let Some(AggCtx::GroupLevel { keys }) = &qctx.agg_ctx
                {
                    for k in base_fields.keys() {
                        let retained = !removed_names.contains(k)
                            && (!assigned_names.contains(k) || renamed_from.contains(k));
                        if retained && !keys.contains(k) {
                            self.error(
                                base.span,
                                format!("record update at group level retains non-grouping field `{k}`"),
                            );
                        }
                    }
                }

                let out_fields = self.apply_record_update(&base_fields, &assigns_ty, &removes, &renames);
                self.make_scalar(
                    ScalarIrKind::RecordUpdate {
                        base: Box::new(bir),
                        assigns: assigns_ir,
                        removes: removes.into_iter().map(|i| i.node).collect(),
                        renames: renames.into_iter().map(|(f, t)| (f.node, t.node)).collect(),
                    },
                    InfType::Record(out_fields),
                    span,
                )
            }
            QExprKind::Call { name, args } => self.check_q_call(name, args, qctx, span),
        }
    }

    fn check_q_call(
        &mut self,
        name: &Ident,
        args: &[QExpr],
        qctx: &mut QueryCtx,
        span: Span,
    ) -> (ScalarIr, InfType) {
        let fname = name.node.as_str();

        if fname == "cast" {
            return self.check_cast_qexpr(name, args, qctx, span);
        }

        // Standard and custom aggregate functions.
        let is_std_agg = matches!(fname, "count" | "count_distinct" | "sum" | "avg" | "min" | "max");
        if is_std_agg || self.dialect.agg_fn_sig(fname).is_some() {
            match &qctx.agg_ctx {
                None => {
                    self.error(name.span, format!("aggregate function `{fname}` is only allowed inside `group_by`, `aggregate`, or `window`"));
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                Some(AggCtx::RowLevel) => {
                    self.error(name.span, format!("nested aggregate or window call `{fname}` is not allowed"));
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                Some(AggCtx::WindowLevel { .. }) if fname == "count_distinct" => {
                    self.error(name.span, "`count_distinct` is not supported in `window` functions (use `group_by` or `aggregate`)");
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                Some(AggCtx::GroupLevel { .. } | AggCtx::WindowLevel { .. }) => {}
            }
            let saved = qctx.agg_ctx.replace(AggCtx::RowLevel);
            let res = match fname {
                "count" if args.is_empty() => (
                    ScalarIrKind::Agg {
                        kind: AggKind::CountAll,
                        arg: None,
                    },
                    InfType::int(),
                ),
                "count" | "count_distinct" => {
                    if args.len() != 1 {
                        self.error(span, format!("`{fname}` expects 1 argument, found {}", args.len()));
                        (ScalarIrKind::Literal(Literal::Unit), InfType::Error)
                    } else {
                        let (air, aty) = self.check_qexpr(&args[0], qctx, None);
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &aty);
                        if !matches!(
                            inner,
                            InfType::Scalar(_) | InfType::Var(_) | InfType::Error | InfType::TypeParam { .. }
                        ) {
                            self.error(
                                args[0].span,
                                format!(
                                    "`{fname}` requires a scalar column expression, found `{}`",
                                    self.tctx.fmt(&aty)
                                ),
                            );
                        }
                        let kind = if fname == "count" {
                            AggKind::Count
                        } else {
                            AggKind::CountDistinct
                        };
                        (
                            ScalarIrKind::Agg {
                                kind,
                                arg: Some(Box::new(air)),
                            },
                            InfType::int(),
                        )
                    }
                }
                "sum" | "avg" => {
                    if args.len() != 1 {
                        self.error(span, format!("`{fname}` expects 1 argument, found {}", args.len()));
                        (ScalarIrKind::Literal(Literal::Unit), InfType::Error)
                    } else {
                        let (air, aty) = self.check_qexpr(&args[0], qctx, None);
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &aty);
                        let ret = match &inner {
                            InfType::Scalar(sc) if self.dialect.is_numeric(sc) => {
                                if fname == "sum" {
                                    InfType::maybe(InfType::Scalar(sc.clone()))
                                } else {
                                    let avg_t = self.dialect.avg_return_type(sc).unwrap_or_else(|| sc.clone());
                                    InfType::maybe(InfType::Scalar(avg_t))
                                }
                            }
                            InfType::Error => InfType::Error,
                            other => {
                                self.error(args[0].span, format!("`{fname}` requires a numeric argument, found `{}`", self.tctx.fmt(other)));
                                InfType::Error
                            }
                        };
                        let kind = if fname == "sum" { AggKind::Sum } else { AggKind::Avg };
                        (
                            ScalarIrKind::Agg {
                                kind,
                                arg: Some(Box::new(air)),
                            },
                            ret,
                        )
                    }
                }
                "min" | "max" => {
                    if args.len() != 1 {
                        self.error(span, format!("`{fname}` expects 1 argument, found {}", args.len()));
                        (ScalarIrKind::Literal(Literal::Unit), InfType::Error)
                    } else {
                        let (air, aty) = self.check_qexpr(&args[0], qctx, None);
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &aty);
                        let ret = match &inner {
                            InfType::Scalar(sc) if self.dialect.is_orderable(sc) => {
                                InfType::maybe(InfType::Scalar(sc.clone()))
                            }
                            InfType::Error => InfType::Error,
                            other => {
                                self.error(args[0].span, format!("`{fname}` requires an orderable argument, found `{}`", self.tctx.fmt(other)));
                                InfType::Error
                            }
                        };
                        let kind = if fname == "min" { AggKind::Min } else { AggKind::Max };
                        (
                            ScalarIrKind::Agg {
                                kind,
                                arg: Some(Box::new(air)),
                            },
                            ret,
                        )
                    }
                }
                _ => {
                    let sig = self.dialect.agg_fn_sig(fname).unwrap();
                    if args.len() != sig.params.len() {
                        self.error(span, format!("`{fname}` expects {} argument(s), found {}", sig.params.len(), args.len()));
                    }
                    let mut air = None;
                    for (a, pt) in args.iter().zip(sig.params.iter()) {
                        let ipt = InfType::from_core(pt);
                        let (ir, aty) = self.check_qexpr(a, qctx, Some(&ipt));
                        if let Err(msg) = self.tctx.coerce(&aty, &InfType::maybe(ipt)) {
                            self.error(a.span, msg);
                        }
                        air = Some(Box::new(ir));
                    }
                    (
                        ScalarIrKind::Agg {
                            kind: AggKind::Custom(fname.to_string()),
                            arg: air,
                        },
                        InfType::from_core(&sig.ret),
                    )
                }
            };
            qctx.agg_ctx = saved;
            return self.make_scalar(res.0, res.1, span);
        }

        // Window-only functions (all require `sort(...)` inside `window(...)`).
        if let Some(wkind) = match fname {
            "row_number" => Some(rpcql_core::WindowFnKind::RowNumber),
            "rank" => Some(rpcql_core::WindowFnKind::Rank),
            "dense_rank" => Some(rpcql_core::WindowFnKind::DenseRank),
            "ntile" => Some(rpcql_core::WindowFnKind::Ntile),
            "percent_rank" => Some(rpcql_core::WindowFnKind::PercentRank),
            "cume_dist" => Some(rpcql_core::WindowFnKind::CumeDist),
            "lag" => Some(rpcql_core::WindowFnKind::Lag),
            "lead" => Some(rpcql_core::WindowFnKind::Lead),
            "first_value" => Some(rpcql_core::WindowFnKind::FirstValue),
            "last_value" => Some(rpcql_core::WindowFnKind::LastValue),
            "nth_value" => Some(rpcql_core::WindowFnKind::NthValue),
            _ => None,
        } {
            match &qctx.agg_ctx {
                Some(AggCtx::WindowLevel { has_sort, has_frame }) => {
                    if !has_sort {
                        self.error(
                            name.span,
                            format!("window function `{fname}` requires a `sort(...)` clause in `window`"),
                        );
                    }
                    let is_ranking_or_nav = matches!(
                        wkind,
                        rpcql_core::WindowFnKind::RowNumber
                            | rpcql_core::WindowFnKind::Rank
                            | rpcql_core::WindowFnKind::DenseRank
                            | rpcql_core::WindowFnKind::Ntile
                            | rpcql_core::WindowFnKind::PercentRank
                            | rpcql_core::WindowFnKind::CumeDist
                            | rpcql_core::WindowFnKind::Lag
                            | rpcql_core::WindowFnKind::Lead
                    );
                    if *has_frame
                        && is_ranking_or_nav
                        && !self.dialect.capabilities().framed_ranking_windows
                    {
                        self.error(
                            name.span,
                            format!(
                                "dialect `{}` does not allow an explicit window frame with `{fname}` (chain a separate `.window(...)` without `rows(...)`/`range(...)`)",
                                self.dialect.name()
                            ),
                        );
                    }
                }
                Some(AggCtx::RowLevel) => {
                    self.error(
                        name.span,
                        format!("nested window or aggregate call `{fname}` is not allowed"),
                    );
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
                None | Some(AggCtx::GroupLevel { .. }) => {
                    self.error(
                        name.span,
                        format!("window function `{fname}` is only allowed inside `window`"),
                    );
                    return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                }
            }
            let saved = qctx.agg_ctx.replace(AggCtx::RowLevel);
            let res = match wkind {
                rpcql_core::WindowFnKind::RowNumber
                | rpcql_core::WindowFnKind::Rank
                | rpcql_core::WindowFnKind::DenseRank => {
                    if !args.is_empty() {
                        self.error(span, format!("`{fname}` expects 0 arguments, found {}", args.len()));
                    }
                    (Vec::new(), InfType::int())
                }
                rpcql_core::WindowFnKind::PercentRank | rpcql_core::WindowFnKind::CumeDist => {
                    if !args.is_empty() {
                        self.error(span, format!("`{fname}` expects 0 arguments, found {}", args.len()));
                    }
                    (Vec::new(), InfType::Scalar(self.dialect.float_literal_type()))
                }
                rpcql_core::WindowFnKind::Ntile => {
                    if args.len() != 1 {
                        self.error(span, format!("`ntile` expects 1 argument, found {}", args.len()));
                        (Vec::new(), InfType::Error)
                    } else {
                        let (nir, nty) = self.check_qexpr(&args[0], qctx, Some(&InfType::int()));
                        if let Err(msg) = self.tctx.unify(&nty, &InfType::int()) {
                            self.error(args[0].span, format!("`ntile` argument must be `int`: {msg}"));
                        }
                        if matches!(nir.kind, ScalarIrKind::Literal(Literal::Int(n)) if n <= 0) {
                            self.error(args[0].span, "`ntile` bucket count must be positive");
                        }
                        (vec![nir], InfType::int())
                    }
                }
                rpcql_core::WindowFnKind::Lag | rpcql_core::WindowFnKind::Lead => {
                    if args.is_empty() || args.len() > 3 {
                        self.error(
                            span,
                            format!("`{fname}` expects 1 to 3 arguments, found {}", args.len()),
                        );
                        (Vec::new(), InfType::Error)
                    } else {
                        let (eir, ety) = self.check_qexpr(&args[0], qctx, None);
                        let (expr_maybe, expr_inner) = unwrap_inf_maybe(&mut self.tctx, &ety);
                        let mut ir_args = vec![eir];
                        let mut def_non_maybe = false;
                        if args.len() >= 2 {
                            let (oir, oty) = self.check_qexpr(&args[1], qctx, Some(&InfType::int()));
                            if let Err(msg) = self.tctx.unify(&oty, &InfType::int()) {
                                self.error(args[1].span, format!("`{fname}` offset must be `int`: {msg}"));
                            }
                            let is_neg_lit = match &oir.kind {
                                ScalarIrKind::Literal(Literal::Int(n)) => *n < 0,
                                ScalarIrKind::Unary {
                                    op: UnOp::Neg,
                                    expr,
                                } => matches!(expr.kind, ScalarIrKind::Literal(Literal::Int(n)) if n > 0),
                                _ => false,
                            };
                            if is_neg_lit {
                                self.error(args[1].span, format!("`{fname}` offset must be non-negative"));
                            }
                            ir_args.push(oir);
                        }
                        if args.len() == 3 {
                            let (dir, dty) = self.check_qexpr(&args[2], qctx, Some(&ety));
                            let (d_maybe, d_inner) = unwrap_inf_maybe(&mut self.tctx, &dty);
                            if let Err(msg) = self.tctx.unify(&expr_inner, &d_inner) {
                                self.error(args[2].span, msg);
                            }
                            def_non_maybe = !d_maybe;
                            ir_args.push(dir);
                        }
                        let ret = if !expr_maybe && def_non_maybe {
                            expr_inner
                        } else {
                            InfType::maybe(expr_inner)
                        };
                        (ir_args, ret)
                    }
                }
                rpcql_core::WindowFnKind::FirstValue | rpcql_core::WindowFnKind::LastValue => {
                    if args.len() != 1 {
                        self.error(span, format!("`{fname}` expects 1 argument, found {}", args.len()));
                        (Vec::new(), InfType::Error)
                    } else {
                        let (eir, ety) = self.check_qexpr(&args[0], qctx, None);
                        (vec![eir], InfType::maybe(ety))
                    }
                }
                rpcql_core::WindowFnKind::NthValue => {
                    if args.len() != 2 {
                        self.error(span, format!("`nth_value` expects 2 arguments, found {}", args.len()));
                        (Vec::new(), InfType::Error)
                    } else {
                        let (eir, ety) = self.check_qexpr(&args[0], qctx, None);
                        let (nir, nty) = self.check_qexpr(&args[1], qctx, Some(&InfType::int()));
                        if let Err(msg) = self.tctx.unify(&nty, &InfType::int()) {
                            self.error(args[1].span, format!("`nth_value` index must be `int`: {msg}"));
                        }
                        if matches!(nir.kind, ScalarIrKind::Literal(Literal::Int(n)) if n <= 0) {
                            self.error(args[1].span, "`nth_value` index must be positive");
                        }
                        (vec![eir, nir], InfType::maybe(ety))
                    }
                }
            };
            qctx.agg_ctx = saved;
            return self.make_scalar(
                ScalarIrKind::WindowCall {
                    kind: wkind,
                    args: res.0,
                },
                res.1,
                span,
            );
        }

        // Built-in `is_unknown`.
        if fname == "is_unknown" {
            if args.len() != 1 {
                self.error(span, format!("`is_unknown` expects 1 argument, found {}", args.len()));
                return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
            }
            let (air, _) = self.check_qexpr(&args[0], qctx, None);
            return self.make_scalar(ScalarIrKind::IsUnknown(Box::new(air)), InfType::bool(), span);
        }

        // Captured script callback `\T -> U` (and forbid script `fn`s).
        if let Some((sidx, entry)) = self.lookup_value(fname) {
            if let ValueEntry::Local { id, ty, .. } = entry {
                let rt = self.tctx.resolve(&ty);
                match rt {
                    InfType::Callback { param, ret } => {
                        self.note_lambda_capture(sidx, id);
                        let exp_elems = unpack_param_types(&self.tctx.resolve(&param), args.len());
                        let mut airs = Vec::new();
                        let mut atys = Vec::new();
                        for (i, a) in args.iter().enumerate() {
                            let (ir, aty) = self.check_qexpr(a, qctx, exp_elems.get(i));
                            airs.push(ir);
                            atys.push(aty);
                        }
                        let packed = pack_param_types(&atys);
                        if let Err(msg) = self.tctx.coerce(&packed, &param) {
                            self.error(span, msg);
                        }
                        let cb_ty = InfType::Callback {
                            param,
                            ret: ret.clone(),
                        };
                        let cap_idx = self.record_capture(qctx, id, Vec::new(), CaptureKind::Callback, &cb_ty, span);
                        return self.make_scalar(
                            ScalarIrKind::CallbackCall {
                                capture: cap_idx,
                                args: airs,
                            },
                            *ret,
                            span,
                        );
                    }
                    InfType::Fn { .. } => {
                        self.error(name.span, format!("cannot call script lambda `{fname}` inside a query expression"));
                        return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                    _ => {
                        self.error(name.span, format!("cannot call `{fname}` of type `{}` inside a query expression", self.tctx.fmt(&rt)));
                        return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
                    }
                }
            }
        }
        if self.fns.contains_key(fname) {
            self.error(name.span, format!("cannot call script function `{fname}` inside a query expression"));
            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
        }

        // Host-engine scalar function (checked before script-only list builtins so dialects may
        // declare query-phase scalar functions with the same name, e.g. MySQL `concat`).
        if let Some(sig) = self.dialect.scalar_fn_sig(fname) {
            if let Some(sem) = &mut self.semantics {
                sem.record_resolution(
                    name.span,
                    Symbol {
                        name: fname.to_string(),
                        kind: SymbolKind::DialectFn,
                        def_span: None,
                        owner: Some(self.dialect.name().to_string()),
                        doc: None,
                        module: None,
                    },
                );
            }
            if args.len() != sig.params.len() {
                self.error(span, format!("`{fname}` expects {} argument(s), found {}", sig.params.len(), args.len()));
            }
            let mut airs = Vec::new();
            let mut checked_args = Vec::new();
            let mut param_tys = Vec::new();
            for (a, pt) in args.iter().zip(sig.params.iter()) {
                let ipt = InfType::from_core(pt);
                let (ir, aty) = self.check_qexpr(a, qctx, Some(&ipt));
                airs.push(ir);
                checked_args.push((aty, a.span));
                param_tys.push(ipt);
            }
            let ret_base = InfType::from_core(&sig.ret);
            let ret = self.check_host_call_types(&checked_args, &param_tys, &ret_base, span);
            return self.make_scalar(
                ScalarIrKind::HostCall {
                    name: fname.to_string(),
                    args: airs,
                },
                ret,
                span,
            );
        }

        if matches!(fname, "len" | "is_empty" | "append" | "concat") {
            self.error(name.span, format!("cannot call script function `{fname}` inside a query expression"));
            return self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span);
        }

        self.error(name.span, format!("unknown function `{fname}` in query expression"));
        self.make_scalar(ScalarIrKind::Literal(Literal::Unit), InfType::Error, span)
    }

    // ---- Test suite checking & lowering ----

    fn check_all_suites(
        &mut self,
        graph: &ModuleGraph,
    ) -> (Vec<rpcql_core::CompiledTestDb>, Vec<rpcql_core::CompiledTestSuite>) {
        // Index all `(module, suite, db)` declarations and detect duplicate suites/dbs.
        let mut db_index: HashMap<(ModulePath, String, String), usize> = HashMap::new();
        let mut suite_list: Vec<(ModulePath, &ast::SuiteDecl)> = Vec::new();
        let mut db_decls: Vec<(usize, ModulePath, String, &ast::TestDbDecl)> = Vec::new();
        let mut seen_suites: HashSet<(ModulePath, String)> = HashSet::new();

        for mod_path in &graph.topo_order {
            let Some(loaded) = graph.modules.get(mod_path) else {
                continue;
            };
            for item in &loaded.program.items {
                if let ast::Item::Suite(sd) = item {
                    self.current_module = mod_path.clone();
                    if !seen_suites.insert((mod_path.clone(), sd.name.node.clone())) {
                        self.error(
                            sd.name.span,
                            format!("duplicate `suite` `{}` in this module", sd.name.node),
                        );
                        continue;
                    }
                    suite_list.push((mod_path.clone(), sd));
                    for sitem in &sd.items {
                        if let ast::SuiteItem::Db(db) = sitem {
                            let key = (mod_path.clone(), sd.name.node.clone(), db.name.node.clone());
                            if db_index.contains_key(&key) {
                                self.error(
                                    db.name.span,
                                    format!(
                                        "duplicate `db` `{}` in suite `{}`",
                                        db.name.node, sd.name.node
                                    ),
                                );
                                continue;
                            }
                            let id = db_decls.len();
                            db_index.insert(key, id);
                            db_decls.push((id, mod_path.clone(), sd.name.node.clone(), db));
                            if self.collect_semantics_for.as_ref() == Some(mod_path)
                                && let Some(sem) = &mut self.saved_semantics
                            {
                                sem.record_definition(
                                    db.name.span,
                                    Symbol {
                                        name: db.name.node.clone(),
                                        kind: SymbolKind::Local,
                                        def_span: Some(db.name.span),
                                        owner: Some(sd.name.node.clone()),
                                        doc: None,
                                        module: mod_opt(mod_path),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }

        // Resolve per-suite `import <suite>::<db>` / `import <mod>::<suite>::<db>` declarations.
        let empty_imports: HashMap<String, ModulePath> = HashMap::new();
        let mut suite_imports: HashMap<(ModulePath, String), HashMap<String, usize>> =
            HashMap::new();
        for (mod_path, sd) in &suite_list {
            self.current_module = mod_path.clone();
            let mod_aliases = self
                .module_snapshots
                .get(mod_path)
                .map(|s| s.imported_modules.clone())
                .unwrap_or_default();
            let mut imports_map = HashMap::new();
            for sitem in &sd.items {
                if let ast::SuiteItem::ImportDb { path, alias, span } = sitem {
                    if let Some(target_id) = resolve_db_path(
                        mod_path,
                        &sd.name.node,
                        path,
                        &mod_aliases,
                        &imports_map,
                        &db_index,
                        false,
                    ) {
                        let local = alias
                            .as_ref()
                            .map_or_else(|| path.last().node.clone(), |a| a.node.clone());
                        if db_index.contains_key(&(mod_path.clone(), sd.name.node.clone(), local.clone()))
                            || imports_map.insert(local.clone(), target_id).is_some()
                        {
                            self.error(
                                *span,
                                format!("duplicate `db` name `{local}` in suite `{}`", sd.name.node),
                            );
                        }
                    } else {
                        self.error(
                            *span,
                            format!(
                                "unknown test db `{}` (expected `<suite>::<db>` or `<module>::<suite>::<db>`)",
                                path.display()
                            ),
                        );
                    }
                }
            }
            suite_imports.insert((mod_path.clone(), sd.name.node.clone()), imports_map);
        }

        // Resolve `db ... from <parent>` edges and check for cycles.
        let mut parents: Vec<Option<usize>> = vec![None; db_decls.len()];
        for (id, mod_path, suite_name, db) in &db_decls {
            self.current_module = mod_path.clone();
            if let Some(p_path) = &db.parent {
                let imports_map = &suite_imports[&(mod_path.clone(), suite_name.clone())];
                let mod_aliases = self
                    .module_snapshots
                    .get(mod_path)
                    .map_or(&empty_imports, |s| &s.imported_modules);
                if let Some(pid) = resolve_db_path(
                    mod_path,
                    suite_name,
                    p_path,
                    mod_aliases,
                    imports_map,
                    &db_index,
                    true,
                ) {
                    parents[*id] = Some(pid);
                } else {
                    self.error(
                        p_path.span(),
                        format!("unknown parent db `{}`", p_path.display()),
                    );
                }
            }
        }
        let mut visit_state = vec![0u8; db_decls.len()];
        for (id, mod_path, _, db) in &db_decls {
            let mut cur = Some(*id);
            let mut trail = Vec::new();
            while let Some(c) = cur {
                if visit_state[c] == 2 {
                    break;
                }
                if visit_state[c] == 1 {
                    self.current_module = mod_path.clone();
                    self.error(
                        db.span,
                        format!("cyclic `db ... from` inheritance involving `{}`", db.name.node),
                    );
                    parents[*id] = None;
                    break;
                }
                visit_state[c] = 1;
                trail.push(c);
                cur = parents[c];
            }
            for c in trail {
                visit_state[c] = 2;
            }
        }

        // Typecheck `db` seed blocks.
        let mut compiled_dbs = Vec::with_capacity(db_decls.len());
        self.in_test = true;
        for (id, mod_path, suite_name, db) in &db_decls {
            let root_scope = self.restore_module_snapshot(mod_path);
            let want_sem = self.collect_semantics_for.as_ref() == Some(mod_path);
            if want_sem {
                self.semantics = self.saved_semantics.take();
            }
            if let (Some(pid), Some(p_path)) = (parents[*id], &db.parent)
                && let Some((_, pmod, psuite, pdb)) = db_decls.get(pid)
                && let Some(sem) = &mut self.semantics
            {
                sem.record_resolution(
                    p_path.last().span,
                    Symbol {
                        name: pdb.name.node.clone(),
                        kind: SymbolKind::Local,
                        def_span: Some(pdb.name.span),
                        owner: Some(psuite.clone()),
                        doc: None,
                        module: mod_opt(pmod),
                    },
                );
            }
            self.current_locals.clear();
            self.current_local_types.clear();
            self.scopes = vec![root_scope];
            let mut seeds = Vec::with_capacity(db.tables.len());
            for tbl in &db.tables {
                let mut compiled = self.check_seed_table_block(tbl);
                self.drain_pending_checks();
                for row in &mut compiled.rows {
                    for (_, e) in row {
                        self.finalize_expr(e, tbl.span);
                    }
                }
                seeds.push(compiled);
            }
            if want_sem {
                if let Some(mut sem) = self.semantics.take() {
                    sem.resolve_all(&mut self.tctx);
                    self.saved_semantics = Some(sem);
                }
            }
            compiled_dbs.push(rpcql_core::CompiledTestDb {
                id: *id,
                module: mod_path.clone(),
                suite: suite_name.clone(),
                name: db.name.node.clone(),
                parent: parents[*id],
                seeds,
            });
        }

        // Typecheck `test` blocks in every suite.
        let mut compiled_suites = Vec::with_capacity(suite_list.len());
        for (mod_path, sd) in &suite_list {
            let root_scope = self.restore_module_snapshot(mod_path);
            let want_sem = self.collect_semantics_for.as_ref() == Some(mod_path);
            if want_sem {
                self.semantics = self.saved_semantics.take();
            }
            let imports_map = &suite_imports[&(mod_path.clone(), sd.name.node.clone())];
            let mut seen_tests = HashSet::new();
            let mut compiled_tests = Vec::new();
            for sitem in &sd.items {
                let ast::SuiteItem::Test(t) = sitem else {
                    continue;
                };
                if !seen_tests.insert(t.name.node.clone()) {
                    self.error(
                        t.name.span,
                        format!("duplicate `test` `{}` in suite `{}`", t.name.node, sd.name.node),
                    );
                }
                let db_id = if let Some(u_path) = &t.using_db {
                    let resolved = resolve_db_path(
                        mod_path,
                        &sd.name.node,
                        u_path,
                        &self.imported_modules,
                        imports_map,
                        &db_index,
                        true,
                    );
                    if let Some(did) = resolved
                        && let Some((_, dmod, dsuite, ddb)) = db_decls.get(did)
                        && let Some(sem) = &mut self.semantics
                    {
                        sem.record_resolution(
                            u_path.last().span,
                            Symbol {
                                name: ddb.name.node.clone(),
                                kind: SymbolKind::Local,
                                def_span: Some(ddb.name.span),
                                owner: Some(dsuite.clone()),
                                doc: None,
                                module: mod_opt(dmod),
                            },
                        );
                    } else if resolved.is_none() {
                        self.error(u_path.span(), format!("unknown test db `{}`", u_path.display()));
                    }
                    resolved
                } else {
                    None
                };

                self.current_type_params.clear();
                self.type_param_spans.clear();
                let mut param_tys = Vec::with_capacity(t.params.len());
                let mut named_params = Vec::with_capacity(t.params.len());
                for (i, p) in t.params.iter().enumerate() {
                    let pty = self.resolve_type_expr(&p.ty);
                    let resolved_pty = self.tctx.deep_resolve(&pty);
                    if self.inf_type_contains_ptr(&resolved_pty) {
                        self.error(
                            p.ty.span,
                            "test parameters cannot contain pointer types (each `params` case runs in its own arena)",
                        );
                    }
                    let pname = match &p.pattern.kind {
                        PatternKind::Binding(id) => id.node.clone(),
                        _ => format!("arg{i}"),
                    };
                    param_tys.push(pty.clone());
                    named_params.push((pname, pty));
                }
                let packed_param_ty = pack_param_types(&param_tys);

                // Check `params { "label": expr, ... }` block.
                self.current_locals.clear();
                self.current_local_types.clear();
                self.scopes = vec![root_scope.clone()];
                let mut compiled_cases = Vec::new();
                match (&t.cases, t.params.is_empty()) {
                    (None, false) => {
                        self.error(
                            t.span,
                            format!(
                                "parameterized test `{}` requires a `params {{ ... }}` block",
                                t.name.node
                            ),
                        );
                    }
                    (Some(cases), true) => {
                        self.error(
                            cases.span,
                            format!(
                                "non-parameterized test `{}` cannot have a `params {{ ... }}` block",
                                t.name.node
                            ),
                        );
                    }
                    (None, true) => {}
                    (Some(cases), false) => {
                        if cases.node.is_empty() {
                            self.error(
                                cases.span,
                                format!("`params` block in test `{}` must have at least one case", t.name.node),
                            );
                        }
                        let mut seen_labels = HashSet::new();
                        for c in &cases.node {
                            if !seen_labels.insert(c.label.node.clone()) {
                                self.error(
                                    c.label.span,
                                    format!("duplicate case label `{}` in test `{}`", c.label.node, t.name.node),
                                );
                            }
                            let mut case_args = Vec::with_capacity(param_tys.len());
                            if param_tys.len() == 1 {
                                let (mut air, aty) = self.check_expr(&c.value, Some(&param_tys[0]));
                                if let Err(msg) = self.tctx.coerce(&aty, &param_tys[0]) {
                                    self.error(c.value.span, msg);
                                }
                                self.drain_pending_checks();
                                self.finalize_expr(&mut air, c.value.span);
                                case_args.push(air);
                            } else {
                                match &c.value.kind {
                                    ast::ExprKind::TupleLit(items) if items.len() == param_tys.len() => {
                                        for (item, pty) in items.iter().zip(param_tys.iter()) {
                                            let (mut air, aty) = self.check_expr(item, Some(pty));
                                            if let Err(msg) = self.tctx.coerce(&aty, pty) {
                                                self.error(item.span, msg);
                                            }
                                            self.drain_pending_checks();
                                            self.finalize_expr(&mut air, item.span);
                                            case_args.push(air);
                                        }
                                    }
                                    _ => {
                                        self.error(
                                            c.value.span,
                                            format!(
                                                "expected tuple of {} argument(s) for case `{}`",
                                                param_tys.len(),
                                                c.label.node
                                            ),
                                        );
                                    }
                                }
                            }
                            compiled_cases.push(rpcql_core::CompiledTestCase {
                                label: c.label.node.clone(),
                                args: case_args,
                            });
                        }
                    }
                }

                // Check test body.
                self.current_locals.clear();
                self.current_local_types.clear();
                self.local_spans.clear();
                self.local_mod_rows.clear();
                self.current_ret_ty = Some(InfType::Unit);
                self.loop_depth = 0;
                self.scopes = vec![root_scope.clone()];
                self.push_scope(true);
                let param_ir = self.bind_fn_params(&t.params, &packed_param_ty, t.span);
                let (mut body_ir, _) = self.check_block(&t.body, None);
                self.pop_scope();
                self.current_ret_ty = None;
                self.drain_pending_checks();

                let mut locals = std::mem::take(&mut self.current_locals);
                let mut param_type = self.encode_type(&packed_param_ty, t.span);
                self.finalize_type(&mut param_type, t.span);
                for loc in &mut locals {
                    self.finalize_type(&mut loc.ty, t.span);
                }
                let mut encoded_named: Vec<(String, Type)> = named_params
                    .iter()
                    .map(|(n, ty)| (n.clone(), self.encode_type(ty, t.span)))
                    .collect();
                for (_, ty) in &mut encoded_named {
                    self.finalize_type(ty, t.span);
                }
                self.finalize_block(&mut body_ir, t.span);

                compiled_tests.push(rpcql_core::CompiledTest {
                    name: t.name.node.clone(),
                    db: db_id,
                    named_params: encoded_named,
                    param: param_ir,
                    param_type,
                    body: body_ir,
                    locals,
                    cases: compiled_cases,
                });
            }
            if want_sem {
                if let Some(mut sem) = self.semantics.take() {
                    sem.resolve_all(&mut self.tctx);
                    self.saved_semantics = Some(sem);
                }
            }
            compiled_suites.push(rpcql_core::CompiledTestSuite {
                module: mod_path.clone(),
                name: sd.name.node.clone(),
                tests: compiled_tests,
            });
        }
        self.in_test = false;
        (compiled_dbs, compiled_suites)
    }

    fn restore_module_snapshot(&mut self, mod_path: &ModulePath) -> Scope {
        self.current_module = mod_path.clone();
        if let Some(snap) = self.module_snapshots.get(mod_path).cloned() {
            self.type_ns = snap.type_ns;
            self.type_aliases = snap.type_aliases;
            self.fns = snap.fns;
            self.imported_modules = snap.imported_modules;
            self.imported_entries = snap.imported_entries;
            snap.root_scope
        } else {
            self.type_aliases.clear();
            Scope::default()
        }
    }

    fn check_seed_table_block(
        &mut self,
        tbl: &ast::SeedTableBlock,
    ) -> rpcql_core::CompiledSeedTable {
        let Some(ts) = self.catalog.get(&tbl.table.node).cloned() else {
            self.error(
                tbl.table.span,
                format!("unknown table `{}` in database catalog", tbl.table.node),
            );
            return rpcql_core::CompiledSeedTable {
                table: tbl.table.node.clone(),
                rows: Vec::new(),
            };
        };
        let mut rows = Vec::with_capacity(tbl.rows.len());
        for row in &tbl.rows {
            let mut supplied = HashSet::new();
            let mut cols = Vec::with_capacity(row.node.len());
            for f in &row.node {
                let k = &f.name;
                if !supplied.insert(k.node.clone()) {
                    self.error(k.span, format!("duplicate column `{}` in seed row", k.node));
                    continue;
                }
                if ts.generated.contains(&k.node) {
                    self.error(
                        k.span,
                        format!("cannot seed generated column `{}.{}`", tbl.table.node, k.node),
                    );
                    continue;
                }
                let Some(col_ty) = ts.columns.get(&k.node) else {
                    self.error(
                        k.span,
                        format!("unknown column `{}` on table `{}`", k.node, tbl.table.node),
                    );
                    continue;
                };
                let expected = InfType::from_core(col_ty);
                let val_expr = match &f.value {
                    Some(v) => v.clone(),
                    None => ast::Expr {
                        kind: ast::ExprKind::Path(ast::TypePath::single(k.clone())),
                        span: k.span,
                    },
                };
                let (vir, vty) = self.check_expr(&val_expr, Some(&expected));
                if let Err(msg) = self.tctx.coerce(&vty, &expected) {
                    self.error(val_expr.span, msg);
                }
                cols.push((k.node.clone(), vir));
            }
            for (col_name, col_ty) in &ts.columns {
                if !supplied.contains(col_name)
                    && !ts.defaults.contains(col_name)
                    && !ts.generated.contains(col_name)
                    && !matches!(col_ty, Type::Maybe(_))
                {
                    self.error(
                        row.span,
                        format!(
                            "missing required column `{col_name}` in seed row for table `{}`",
                            tbl.table.node
                        ),
                    );
                }
            }
            rows.push(cols);
        }
        rpcql_core::CompiledSeedTable {
            table: tbl.table.node.clone(),
            rows,
        }
    }

    fn try_check_test_call(
        &mut self,
        path: &ast::TypePath,
        args: &[ast::Expr],
        span: Span,
    ) -> Option<(ExprIr, InfType)> {
        if path.is_single() {
            let name = path.first().node.as_str();
            if let Some(kind) = match name {
                "assert" => Some(rpcql_core::AssertKind::True),
                "assert_eq" => Some(rpcql_core::AssertKind::Eq),
                "assert_ne" => Some(rpcql_core::AssertKind::Ne),
                "assert_bag_eq" => Some(rpcql_core::AssertKind::BagEq),
                _ => None,
            } {
                let min_args = if kind == rpcql_core::AssertKind::True { 1 } else { 2 };
                if args.len() < min_args || args.len() > min_args + 1 {
                    self.error(
                        span,
                        format!(
                            "`{name}` expects {min_args} or {} argument(s), found {}",
                            min_args + 1,
                            args.len()
                        ),
                    );
                    return Some(self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Unit, span));
                }
                let mut ir_args = Vec::with_capacity(min_args);
                match kind {
                    rpcql_core::AssertKind::True => {
                        let (cir, cty) = self.check_expr(&args[0], Some(&InfType::bool()));
                        let (_, inner) = unwrap_inf_maybe(&mut self.tctx, &cty);
                        if !matches!(inner, InfType::Error)
                            && self.tctx.unify(&inner, &InfType::bool()).is_err()
                        {
                            self.error(
                                args[0].span,
                                format!("`assert` expects `bool`, found `{}`", self.tctx.fmt(&cty)),
                            );
                        }
                        ir_args.push(cir);
                    }
                    rpcql_core::AssertKind::Eq | rpcql_core::AssertKind::Ne => {
                        let (air, aty) = self.check_expr(&args[0], None);
                        let (bir, bty) = self.check_expr(&args[1], Some(&aty));
                        let (_, ai) = unwrap_inf_maybe(&mut self.tctx, &aty);
                        let (_, bi) = unwrap_inf_maybe(&mut self.tctx, &bty);
                        if let Err(msg) = self.tctx.unify(&ai, &bi) {
                            self.error(span, msg);
                        }
                        ir_args.push(air);
                        ir_args.push(bir);
                    }
                    rpcql_core::AssertKind::BagEq => {
                        let (air, aty) = self.check_expr(&args[0], None);
                        let (bir, bty) = self.check_expr(&args[1], Some(&aty));
                        let ar = self.tctx.resolve(&aty);
                        let br = self.tctx.resolve(&bty);
                        match (ar, br) {
                            (InfType::List(ae), InfType::List(be)) => {
                                if let Err(msg) = self.tctx.unify(&ae, &be) {
                                    self.error(span, msg);
                                }
                            }
                            (InfType::Error, _) | (_, InfType::Error) => {}
                            (l, r) => {
                                self.error(
                                    span,
                                    format!(
                                        "`assert_bag_eq` expects two `List<T>` values, found `{}` and `{}`",
                                        self.tctx.fmt(&l),
                                        self.tctx.fmt(&r)
                                    ),
                                );
                            }
                        }
                        ir_args.push(air);
                        ir_args.push(bir);
                    }
                }
                let message = if args.len() == min_args + 1 {
                    let (mir, mty) = self.check_expr(&args[min_args], None);
                    let mr = self.tctx.resolve(&mty);
                    let is_str = matches!(&mr, InfType::Scalar(s) if *s == self.dialect.string_literal_type());
                    if !is_str && !matches!(mr, InfType::Error) {
                        self.error(
                            args[min_args].span,
                            format!("assertion message must be a string, found `{}`", self.tctx.fmt(&mr)),
                        );
                    }
                    Some(Box::new(mir))
                } else {
                    None
                };
                return Some(self.make_expr(
                    ExprIrKind::Assert {
                        kind,
                        args: ir_args,
                        message,
                    },
                    InfType::Unit,
                    span,
                ));
            }
            if name == "assert_err" {
                if args.len() != 1 {
                    self.error(span, format!("`assert_err` expects 1 argument, found {}", args.len()));
                    return Some(self.make_expr(ExprIrKind::Literal(Literal::Unit), InfType::Unit, span));
                }
                let (eir, _) = self.check_expr(&args[0], None);
                return Some(self.make_expr(
                    ExprIrKind::AssertErr {
                        expr: Box::new(eir),
                    },
                    InfType::Unit,
                    span,
                ));
            }
        }

        // Check query / modify call (local, imported, or qualified).
        if let Some((is_query, runtime_name, named_params, ret_ty, src_mod, sym_name, def_span, doc)) =
            self.resolve_test_entry_path(path)
        {
            if let Some(sem) = &mut self.semantics {
                if !path.is_single() && !src_mod.is_empty() {
                    let prefix_span = path.segments[0]
                        .span
                        .merge(path.segments[path.segments.len() - 2].span);
                    sem.record_resolution(
                        prefix_span,
                        Symbol {
                            name: src_mod.join("::"),
                            kind: SymbolKind::Module,
                            def_span: Some(Span::new(0, 0)),
                            owner: None,
                            doc: None,
                            module: mod_opt(&src_mod),
                        },
                    );
                }
                sem.record_resolution(
                    path.last().span,
                    Symbol {
                        name: sym_name,
                        kind: if is_query {
                            SymbolKind::Query
                        } else {
                            SymbolKind::Modify
                        },
                        def_span,
                        owner: None,
                        doc,
                        module: mod_opt(&src_mod),
                    },
                );
            }
            if args.len() != named_params.len() {
                self.error(
                    span,
                    format!(
                        "{} `{runtime_name}` expects {} argument(s), found {}",
                        if is_query { "query" } else { "modify" },
                        named_params.len(),
                        args.len()
                    ),
                );
            }
            let mut ir_args = Vec::with_capacity(args.len());
            for (i, arg) in args.iter().enumerate() {
                let expected = named_params.get(i).map(|(_, t)| InfType::from_core(t));
                let (air, aty) = self.check_expr(arg, expected.as_ref());
                if let Some(exp) = &expected
                    && let Err(msg) = self.tctx.coerce(&aty, exp)
                {
                    self.error(arg.span, msg);
                }
                ir_args.push(air);
            }
            let mat_ty = self.materialize_entry_type(&ret_ty);
            let kind = if is_query {
                ExprIrKind::ExecQuery {
                    query: runtime_name,
                    args: ir_args,
                }
            } else {
                ExprIrKind::ExecModify {
                    modify: runtime_name,
                    args: ir_args,
                }
            };
            return Some(self.make_expr(kind, mat_ty, span));
        }
        None
    }

    fn resolve_test_entry_path(
        &self,
        path: &ast::TypePath,
    ) -> Option<(
        bool,
        String,
        Vec<(String, Type)>,
        Type,
        ModulePath,
        String,
        Option<Span>,
        Option<String>,
    )> {
        let lookup_in = |mod_path: &ModulePath, sym_name: &str| {
            let exports = self.module_exports.get(mod_path)?;
            if let Some(q) = exports.queries.iter().find(|q| q.name == sym_name) {
                return Some((
                    true,
                    qualify_name(mod_path, &q.name, "::"),
                    q.named_params.clone(),
                    q.return_type.clone(),
                    mod_path.clone(),
                    q.name.clone(),
                    exports.query_spans.get(sym_name).copied(),
                    q.doc.clone(),
                ));
            }
            if let Some(m) = exports.modifications.iter().find(|m| m.name == sym_name) {
                return Some((
                    false,
                    qualify_name(mod_path, &m.name, "::"),
                    m.named_params.clone(),
                    m.return_type.clone(),
                    mod_path.clone(),
                    m.name.clone(),
                    exports.mod_spans.get(sym_name).copied(),
                    m.doc.clone(),
                ));
            }
            None
        };

        if path.is_single() {
            let name = path.first().node.as_str();
            if let Some(found) = lookup_in(&self.current_module, name) {
                return Some(found);
            }
            for (src_mod, sym_name, alias, _) in &self.imported_entries {
                let local = alias.as_deref().unwrap_or(sym_name.as_str());
                if local == name
                    && let Some(found) = lookup_in(src_mod, sym_name)
                {
                    return Some(found);
                }
            }
            return None;
        }
        let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
        let member = &segs[segs.len() - 1];
        let prefix = &segs[..segs.len() - 1];
        if prefix.len() == 1
            && let Some(target_mod) = self.imported_modules.get(&prefix[0])
            && let Some(found) = lookup_in(target_mod, member)
        {
            return Some(found);
        }
        lookup_in(&prefix.to_vec(), member)
    }

    fn materialize_entry_type(&self, ty: &Type) -> InfType {
        self.materialize_inf_type(InfType::from_core(ty))
    }

    fn materialize_inf_type(&self, ty: InfType) -> InfType {
        match ty {
            InfType::Rel(inner) => InfType::list(self.materialize_inf_type(*inner)),
            InfType::First(inner) => InfType::maybe(self.materialize_inf_type(*inner)),
            InfType::One(inner) => self.materialize_inf_type(*inner),
            InfType::Mod(inner) => match *inner {
                InfType::Rel(row) => InfType::list(self.materialize_inf_type(*row)),
                other => self.materialize_inf_type(other),
            },
            InfType::Maybe(inner) => InfType::maybe(self.materialize_inf_type(*inner)),
            InfType::List(inner) => InfType::list(self.materialize_inf_type(*inner)),
            InfType::Tuple(items) => {
                InfType::Tuple(items.into_iter().map(|t| self.materialize_inf_type(t)).collect())
            }
            InfType::Record(fields) => InfType::Record(
                fields
                    .into_iter()
                    .map(|(k, v)| (k, self.materialize_inf_type(v)))
                    .collect(),
            ),
            InfType::Struct { id, name, args } => {
                let args = args.into_iter().map(|a| self.materialize_inf_type(a)).collect();
                let s = InfType::Struct { id, name, args };
                let mut seen_s = HashSet::new();
                let mut seen_e = HashSet::new();
                if self.struct_has_query_type(id, &mut seen_s, &mut seen_e) {
                    InfType::materialized(s)
                } else {
                    s
                }
            }
            InfType::Enum { id, name, args } => {
                let args = args.into_iter().map(|a| self.materialize_inf_type(a)).collect();
                let e = InfType::Enum { id, name, args };
                let mut seen_s = HashSet::new();
                let mut seen_e = HashSet::new();
                if self.enum_has_query_type(id, &mut seen_s, &mut seen_e) {
                    InfType::materialized(e)
                } else {
                    e
                }
            }
            InfType::Materialized(inner) => InfType::materialized(*inner),
            other => other,
        }
    }

    fn struct_has_query_type(
        &self,
        id: StructId,
        seen_s: &mut HashSet<StructId>,
        seen_e: &mut HashSet<EnumId>,
    ) -> bool {
        if !seen_s.insert(id) {
            return false;
        }
        self.structs.get(&id).is_some_and(|def| {
            def.fields
                .iter()
                .any(|f| self.type_has_query_type(&f.ty, seen_s, seen_e))
        })
    }

    fn enum_has_query_type(
        &self,
        id: EnumId,
        seen_s: &mut HashSet<StructId>,
        seen_e: &mut HashSet<EnumId>,
    ) -> bool {
        if !seen_e.insert(id) {
            return false;
        }
        self.enums.get(&id).is_some_and(|def| {
            def.variants.iter().any(|v| match &v.kind {
                EnumVariantKind::Unit => false,
                EnumVariantKind::Tuple(ts) => {
                    ts.iter().any(|t| self.type_has_query_type(t, seen_s, seen_e))
                }
                EnumVariantKind::Struct(fs) => fs
                    .iter()
                    .any(|f| self.type_has_query_type(&f.ty, seen_s, seen_e)),
            })
        })
    }

    fn type_has_query_type(
        &self,
        ty: &Type,
        seen_s: &mut HashSet<StructId>,
        seen_e: &mut HashSet<EnumId>,
    ) -> bool {
        match ty {
            Type::Rel(_) | Type::First(_) | Type::One(_) | Type::Mod(_) => true,
            Type::Maybe(inner) | Type::List(inner) | Type::Ptr(inner) => {
                self.type_has_query_type(inner, seen_s, seen_e)
            }
            Type::Tuple(ts) => ts.iter().any(|t| self.type_has_query_type(t, seen_s, seen_e)),
            Type::Record(rec) => rec
                .fields
                .values()
                .any(|t| self.type_has_query_type(t, seen_s, seen_e)),
            Type::Struct { id, args, .. } => {
                args.iter().any(|a| self.type_has_query_type(a, seen_s, seen_e))
                    || self.struct_has_query_type(*id, seen_s, seen_e)
            }
            Type::Enum { id, args, .. } => {
                args.iter().any(|a| self.type_has_query_type(a, seen_s, seen_e))
                    || self.enum_has_query_type(*id, seen_s, seen_e)
            }
            _ => false,
        }
    }

    fn expects_materialized_struct(&mut self, expected: Option<&InfType>, sid: StructId) -> bool {
        if !self.in_test {
            return false;
        }
        let Some(exp) = expected else {
            return false;
        };
        let inner = match self.tctx.resolve(exp) {
            InfType::Maybe(m) => self.tctx.resolve(&m),
            other => other,
        };
        matches!(
            inner,
            InfType::Materialized(m) if matches!(self.tctx.resolve(&m), InfType::Struct { id, .. } if id == sid)
        )
    }

    fn expects_materialized_enum(&mut self, expected: Option<&InfType>, eid: EnumId) -> bool {
        if !self.in_test {
            return false;
        }
        let Some(exp) = expected else {
            return false;
        };
        let inner = match self.tctx.resolve(exp) {
            InfType::Maybe(m) => self.tctx.resolve(&m),
            other => other,
        };
        matches!(
            inner,
            InfType::Materialized(m) if matches!(self.tctx.resolve(&m), InfType::Enum { id, .. } if id == eid)
        )
    }
}

fn resolve_db_path(
    cur_mod: &ModulePath,
    cur_suite: &str,
    path: &ast::TypePath,
    imported_modules: &HashMap<String, ModulePath>,
    suite_imports: &HashMap<String, usize>,
    db_index: &HashMap<(ModulePath, String, String), usize>,
    allow_local: bool,
) -> Option<usize> {
    let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
    if segs.len() == 1 && allow_local {
        if let Some(&id) = db_index.get(&(cur_mod.clone(), cur_suite.to_string(), segs[0].clone())) {
            return Some(id);
        }
        return suite_imports.get(&segs[0]).copied();
    }
    if segs.len() == 2 {
        // Same-module `<suite>::<db>`.
        if let Some(&id) = db_index.get(&(cur_mod.clone(), segs[0].clone(), segs[1].clone())) {
            return Some(id);
        }
    }
    if segs.len() >= 3 {
        // Cross-module `<mod...>::<suite>::<db>`, expanding any leading imported module alias.
        let mod_prefix = &segs[..segs.len() - 2];
        let target_suite = segs[segs.len() - 2].clone();
        let target_db = segs[segs.len() - 1].clone();
        if let Some(mapped) = imported_modules.get(&mod_prefix[0]) {
            let mut aliased_mod = mapped.clone();
            aliased_mod.extend_from_slice(&mod_prefix[1..]);
            if let Some(&id) =
                db_index.get(&(aliased_mod, target_suite.clone(), target_db.clone()))
            {
                return Some(id);
            }
        }
        if let Some(&id) = db_index.get(&(mod_prefix.to_vec(), target_suite, target_db)) {
            return Some(id);
        }
    }
    None
}

fn try_ast_lvalue(expr: &ast::Expr) -> Option<ast::LValue> {
    match &expr.kind {
        ast::ExprKind::Path(p) if p.is_single() => Some(ast::LValue::Local(p.first().clone())),
        ast::ExprKind::Deref(inner) => Some(ast::LValue::Deref(Box::new(try_ast_lvalue(inner)?))),
        ast::ExprKind::FieldAccess { base, field } if !field.node.is_empty() => Some(ast::LValue::Field {
            base: Box::new(try_ast_lvalue(base)?),
            field: field.clone(),
        }),
        _ => None,
    }
}

fn format_decl_params(params: &[ast::Param], packed: &InfType, tctx: &TypeCtx) -> String {
    if params.is_empty() {
        return String::new();
    }
    let tys: Vec<String> = match (params.len(), packed) {
        (1, ty) => vec![tctx.fmt(ty)],
        (_, InfType::Tuple(ts)) => ts.iter().map(|t| tctx.fmt(t)).collect(),
        _ => vec![tctx.fmt(packed); params.len()],
    };
    params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let name = match &p.pattern.kind {
                PatternKind::Binding(ident) => ident.node.as_str(),
                _ => "_",
            };
            let ty = tys.get(i).map(String::as_str).unwrap_or("_");
            format!("{name}: {ty}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn pack_param_types(tys: &[InfType]) -> InfType {
    match tys.len() {
        0 => InfType::Unit,
        1 => tys[0].clone(),
        _ => InfType::Tuple(tys.to_vec()),
    }
}

fn unpack_param_types(ty: &InfType, arity: usize) -> Vec<InfType> {
    match (ty, arity) {
        (_, 0) => Vec::new(),
        (t, 1) => vec![t.clone()],
        (InfType::Tuple(ts), n) if ts.len() == n => ts.clone(),
        _ => Vec::new(),
    }
}

const MAX_EQ_CHECK_DEPTH: usize = 128;

enum EqCheck {
    Ok,
    Pending,
    Err(String),
}

#[derive(PartialEq, Eq)]
struct EqVisitKey {
    is_enum: bool,
    id: u32,
    is_mat: bool,
    args: Vec<InfType>,
}

fn format_non_eq(path: &[String], leaf: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("{} has non-equatable type {leaf}", path.join(" -> "))
    }
}

fn inf_type_contains_materialized(ty: &InfType) -> bool {
    match ty {
        InfType::Materialized(_) => true,
        InfType::Maybe(t)
        | InfType::List(t)
        | InfType::Rel(t)
        | InfType::First(t)
        | InfType::One(t)
        | InfType::Mod(t)
        | InfType::Ptr(t) => inf_type_contains_materialized(t),
        InfType::Tuple(ts) => ts.iter().any(inf_type_contains_materialized),
        InfType::Struct { args, .. } | InfType::Enum { args, .. } => {
            args.iter().any(inf_type_contains_materialized)
        }
        InfType::Record(fs) => fs.values().any(inf_type_contains_materialized),
        InfType::Fn { param, ret } | InfType::Callback { param, ret } => {
            inf_type_contains_materialized(param) || inf_type_contains_materialized(ret)
        }
        InfType::Var(_)
        | InfType::Error
        | InfType::Scalar(_)
        | InfType::Unit
        | InfType::TypeParam { .. } => false,
    }
}

fn unwrap_inf_maybe(tctx: &mut TypeCtx, ty: &InfType) -> (bool, InfType) {
    let r = tctx.resolve(ty);
    match r {
        InfType::Maybe(inner) => (true, tctx.resolve(&inner)),
        other => (false, other),
    }
}

fn nullable_fields(fields: &BTreeMap<String, InfType>) -> BTreeMap<String, InfType> {
    fields
        .iter()
        .map(|(k, v)| (k.clone(), InfType::maybe(v.clone())))
        .collect()
}

fn collect_q_conjuncts<'a>(expr: &'a QExpr, out: &mut Vec<&'a QExpr>) {
    if let QExprKind::Binary {
        op: BinOp::And,
        left,
        right,
    } = &expr.kind
    {
        collect_q_conjuncts(left, out);
        collect_q_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn as_ident_field(expr: &QExpr) -> Option<(&str, &str)> {
    if let QExprKind::FieldAccess { base, field } = &expr.kind {
        if let QExprKind::Ident(ident) = &base.kind {
            return Some((ident.node.as_str(), field.node.as_str()));
        }
    }
    None
}

fn pattern_covers_top_level_unknown(pat: &Pattern) -> bool {
    match &pat.kind {
        PatternKind::Literal(Literal::Unknown) => true,
        PatternKind::Or(alts) => alts.iter().any(pattern_covers_top_level_unknown),
        _ => false,
    }
}

fn pattern_matches_top_level_unknown_or_wild(pat: &Pattern) -> bool {
    match &pat.kind {
        PatternKind::Literal(Literal::Unknown) | PatternKind::Wildcard => true,
        PatternKind::Or(alts) => alts.iter().any(pattern_matches_top_level_unknown_or_wild),
        _ => false,
    }
}

fn block_diverges(block: &BlockIr) -> bool {
    if block.stmts.iter().any(stmt_diverges) {
        return true;
    }
    block.tail.as_deref().is_some_and(expr_diverges)
}

fn stmt_diverges(stmt: &StmtIr) -> bool {
    match stmt {
        StmtIr::Return(_) | StmtIr::Break | StmtIr::Continue => true,
        StmtIr::Expr(e) => expr_diverges(e),
        StmtIr::Let { value, .. }
        | StmtIr::LetElse { value, .. }
        | StmtIr::Assign { value, .. } => expr_diverges(value),
    }
}

fn expr_diverges(expr: &ExprIr) -> bool {
    match &expr.kind {
        ExprIrKind::Block(b) => block_diverges(b),
        ExprIrKind::If {
            then_block,
            else_expr: Some(e),
            ..
        }
        | ExprIrKind::IfLet {
            then_block,
            else_expr: Some(e),
            ..
        } => block_diverges(then_block) && expr_diverges(e),
        ExprIrKind::Match { arms, .. } => arms.iter().all(|a| expr_diverges(&a.body)),
        _ => false,
    }
}

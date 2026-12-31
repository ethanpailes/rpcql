pub mod analysis;
#[cfg(feature = "arbitrary")]
pub mod arbitrary_ast;
pub mod ast;
pub mod checker;
pub mod diag;
pub mod exhaust;
pub mod infer;
pub mod interface;
pub mod lexer;
pub mod loader;
pub mod parser;
pub mod pretty;
pub mod semantics;
pub mod token;

pub use diag::{CompileResult, Diagnostic};
pub use loader::{FsModuleLoader, MemoryModuleLoader, ModuleGraph, ModuleLoader, ModulePath, NoopModuleLoader};
use rpcql_core::{Catalog, CompiledModule, Dialect, InterfaceSchema};
pub use semantics::{DotCompletion, SemanticIndex, Symbol, SymbolKind};

#[derive(Debug, Clone, PartialEq)]
pub struct CompileOutput {
    pub module: CompiledModule,
    pub interface: InterfaceSchema,
}

/// Output of [`analyze`], preserving tokens, comments, partial AST, and semantic information
/// even when lex, parse, typecheck, or analysis diagnostics are present.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisOutput {
    pub tokens: Vec<token::Token>,
    pub comments: Vec<lexer::Comment>,
    pub program: ast::Program,
    pub module: Option<CompiledModule>,
    pub semantics: SemanticIndex,
    pub diagnostics: Vec<Diagnostic>,
}

/// Lexes, parses, typechecks, and lowers an rpcql source module against `catalog` and `dialect`.
pub fn compile<D: Dialect + ?Sized>(
    source: &str,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<CompileOutput> {
    compile_with_loader(source, &NoopModuleLoader, catalog, dialect)
}

/// Compiles `entry_source` and all transitively referenced `.rpcql` modules using `loader`.
pub fn compile_with_loader<D: Dialect + ?Sized>(
    entry_source: &str,
    loader: &dyn ModuleLoader,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<CompileOutput> {
    let graph = loader::load_graph(entry_source, loader);
    if !graph.diagnostics.is_empty() {
        return Err(graph.diagnostics);
    }
    let module = checker::check_graph_and_lower(&graph, catalog, dialect)?;
    let interface = interface::build_interface(&module);
    Ok(CompileOutput { module, interface })
}

/// Compiles `entry_source`, optional additional test files (`extras`), and all transitive
/// dependencies into a standalone [`rpcql_core::CompiledTestPlan`] (leaving production
/// [`CompiledModule`] and `content_hash` unaffected).
pub fn compile_for_tests<D: Dialect + ?Sized>(
    entry_source: &str,
    extras: Vec<(ModulePath, String)>,
    loader: &dyn ModuleLoader,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<rpcql_core::CompiledTestPlan> {
    let graph = loader::load_graph_with_extras(Vec::new(), entry_source, extras, loader);
    if !graph.diagnostics.is_empty() {
        return Err(graph.diagnostics);
    }
    checker::check_graph_for_tests(&graph, catalog, dialect)
}

/// Lossy analysis entrypoint for editor / LSP tooling. Runs lexing, parsing, and typechecking
/// end-to-end while retaining partial results and an opt-in [`SemanticIndex`].
pub fn analyze<D: Dialect + ?Sized>(source: &str, catalog: &Catalog, dialect: &D) -> AnalysisOutput {
    analyze_with_loader(Vec::new(), source, &NoopModuleLoader, catalog, dialect)
}

/// Lossy multi-file analysis entrypoint for editor / LSP tooling.
/// `root_path` is the module path of `source` (empty `vec![]` for the entry file).
pub fn analyze_with_loader<D: Dialect + ?Sized>(
    root_path: ModulePath,
    source: &str,
    loader: &dyn ModuleLoader,
    catalog: &Catalog,
    dialect: &D,
) -> AnalysisOutput {
    let graph = loader::load_graph_for(root_path.clone(), source, loader);
    let mut diagnostics = graph.diagnostics.clone();
    let check_out = checker::check_graph_and_analyze(&graph, catalog, dialect);
    diagnostics.extend(check_out.errors);
    let root = graph.modules.get(&root_path).expect("root module present");
    let module = if diagnostics.is_empty() {
        check_out.module
    } else {
        None
    };
    AnalysisOutput {
        tokens: root.tokens.clone(),
        comments: root.comments.clone(),
        program: root.program.clone(),
        module,
        semantics: check_out.semantics,
        diagnostics,
    }
}

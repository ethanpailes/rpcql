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
pub fn compile<D: Dialect>(
    source: &str,
    catalog: &Catalog,
    dialect: &D,
) -> CompileResult<CompileOutput> {
    compile_with_loader(source, &NoopModuleLoader, catalog, dialect)
}

/// Compiles `entry_source` and all transitively referenced `.rpcql` modules using `loader`.
pub fn compile_with_loader<D: Dialect>(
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

/// Lossy analysis entrypoint for editor / LSP tooling. Runs lexing, parsing, and typechecking
/// end-to-end while retaining partial results and an opt-in [`SemanticIndex`].
pub fn analyze<D: Dialect>(source: &str, catalog: &Catalog, dialect: &D) -> AnalysisOutput {
    analyze_with_loader(Vec::new(), source, &NoopModuleLoader, catalog, dialect)
}

/// Lossy multi-file analysis entrypoint for editor / LSP tooling.
/// `root_path` is the module path of `source` (empty `vec![]` for the entry file).
pub fn analyze_with_loader<D: Dialect>(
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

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
pub mod parser;
pub mod pretty;
pub mod semantics;
pub mod token;

pub use diag::{CompileResult, Diagnostic};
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
    let tokens = lexer::lex(source)?;
    let program = parser::parse(tokens)?;
    let module = checker::check_and_lower(&program, catalog, dialect)?;
    let interface = interface::build_interface(&module);
    Ok(CompileOutput { module, interface })
}

/// Lossy analysis entrypoint for editor / LSP tooling. Runs lexing, parsing, and typechecking
/// end-to-end while retaining partial results and an opt-in [`SemanticIndex`].
pub fn analyze<D: Dialect>(source: &str, catalog: &Catalog, dialect: &D) -> AnalysisOutput {
    let lex_out = lexer::lex_lossy(source);
    let mut diagnostics = lex_out.errors;
    let parse_out = parser::parse_lossy(lex_out.tokens.clone());
    diagnostics.extend(parse_out.errors);
    let check_out = checker::check_and_analyze(&parse_out.program, catalog, dialect);
    diagnostics.extend(check_out.errors);
    let module = if diagnostics.is_empty() {
        check_out.module
    } else {
        None
    };
    AnalysisOutput {
        tokens: lex_out.tokens,
        comments: lex_out.comments,
        program: parse_out.program,
        module,
        semantics: check_out.semantics,
        diagnostics,
    }
}

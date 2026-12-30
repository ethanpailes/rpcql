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
pub mod token;

pub use diag::{CompileResult, Diagnostic};
use rpcql_core::{Catalog, CompiledModule, Dialect, InterfaceSchema};

#[derive(Debug, Clone, PartialEq)]
pub struct CompileOutput {
    pub module: CompiledModule,
    pub interface: InterfaceSchema,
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

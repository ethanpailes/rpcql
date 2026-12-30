#![no_main]

use arbitrary::Unstructured;
use libfuzzer_sys::fuzz_target;
use rpcql_compiler::{arbitrary_ast, lexer, parser, pretty};

fuzz_target!(|data: &[u8]| {
    let mut u = Unstructured::new(data);
    let Ok(program) = arbitrary_ast::gen_program(&mut u) else {
        return;
    };
    let rendered = pretty::pretty_program(&program);
    let tokens = lexer::lex(&rendered)
        .unwrap_or_else(|e| panic!("lex failed on pretty-printed AST:\n{rendered}\nerrors: {e:?}"));
    let reparsed = parser::parse(tokens)
        .unwrap_or_else(|e| panic!("parse failed on pretty-printed AST:\n{rendered}\nerrors: {e:?}"));
    assert_eq!(
        pretty::strip_spans(&reparsed),
        pretty::strip_spans(&program),
        "AST round-trip mismatch for:\n{rendered}"
    );
});

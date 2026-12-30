#![no_main]

use libfuzzer_sys::fuzz_target;
use rpcql_compiler::{lexer, parser};

fuzz_target!(|data: &[u8]| {
    if let Ok(src) = std::str::from_utf8(data) {
        if let Ok(tokens) = lexer::lex(src) {
            let _ = parser::parse(tokens);
        }
    }
});

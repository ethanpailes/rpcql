use crate::diag::{CompileResult, Diagnostic};
use crate::token::{Token, TokenKind};
use rpcql_core::Span;

/// A non-doc comment preserved by [`lex_lossy`] for formatting and editor tooling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub text: String,
    pub span: Span,
    pub is_block: bool,
}

/// Output of [`lex_lossy`], retaining tokens and comments even when lexical errors occur.
#[derive(Debug, Clone, PartialEq)]
pub struct LexOutput {
    pub tokens: Vec<Token>,
    pub comments: Vec<Comment>,
    pub errors: Vec<Diagnostic>,
}

pub fn lex(source: &str) -> CompileResult<Vec<Token>> {
    let out = lex_lossy(source);
    if out.errors.is_empty() {
        Ok(out.tokens)
    } else {
        Err(out.errors)
    }
}

pub fn lex_lossy(source: &str) -> LexOutput {
    let mut lexer = Lexer {
        source,
        pos: 0,
        prev_was_dot: false,
        comments: Vec::new(),
        errors: Vec::new(),
    };
    let mut tokens = Vec::new();
    loop {
        lexer.skip_whitespace_and_comments();
        let start = lexer.pos;
        let Some(ch) = lexer.peek() else {
            tokens.push(Token {
                kind: TokenKind::Eof,
                span: Span::new(start, start),
            });
            break;
        };

        // Doc comments: `///` (not `////`)
        if ch == '/' && lexer.rest().starts_with("///") && !lexer.rest().starts_with("////") {
            lexer.pos += 3;
            let content_start = lexer.pos;
            while let Some(c) = lexer.peek() {
                if c == '\n' {
                    break;
                }
                lexer.bump();
            }
            let raw = &lexer.source[content_start..lexer.pos];
            let trimmed = raw.strip_prefix(' ').unwrap_or(raw).trim_end_matches('\r');
            tokens.push(Token {
                kind: TokenKind::DocComment(trimmed.to_string()),
                span: Span::new(start, lexer.pos),
            });
            lexer.prev_was_dot = false;
            continue;
        }

        let kind = if ch.is_ascii_alphabetic() || ch == '_' {
            lexer.lex_ident()
        } else if ch.is_ascii_digit() {
            lexer.lex_number()
        } else if ch == '"' {
            lexer.lex_string()
        } else {
            lexer.lex_punct()
        };

        if let Some(kind) = kind {
            lexer.prev_was_dot = matches!(kind, TokenKind::Dot);
            tokens.push(Token {
                kind,
                span: Span::new(start, lexer.pos),
            });
        }
    }

    LexOutput {
        tokens,
        comments: lexer.comments,
        errors: lexer.errors,
    }
}

struct Lexer<'a> {
    source: &'a str,
    pos: usize,
    prev_was_dot: bool,
    comments: Vec<Comment>,
    errors: Vec<Diagnostic>,
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        &self.source[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut it = self.rest().chars();
        it.next()?;
        it.next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while let Some(c) = self.peek() {
                if c.is_ascii_whitespace() {
                    self.bump();
                } else {
                    break;
                }
            }
            if self.rest().starts_with("//") {
                // Leave `///` (not `////`) for doc comment tokenization.
                if self.rest().starts_with("///") && !self.rest().starts_with("////") {
                    break;
                }
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.bump();
                }
                let text = self.source[start..self.pos].trim_end_matches('\r').to_string();
                self.comments.push(Comment {
                    text,
                    span: Span::new(start, self.pos),
                    is_block: false,
                });
                continue;
            }
            if self.rest().starts_with("/*") {
                let start = self.pos;
                self.pos += 2;
                let mut closed = false;
                while self.pos < self.source.len() {
                    if self.rest().starts_with("*/") {
                        self.pos += 2;
                        closed = true;
                        break;
                    }
                    self.bump();
                }
                if !closed {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        "unterminated block comment",
                    ));
                }
                self.comments.push(Comment {
                    text: self.source[start..self.pos].to_string(),
                    span: Span::new(start, self.pos),
                    is_block: true,
                });
                continue;
            }
            break;
        }
    }

    fn lex_ident(&mut self) -> Option<TokenKind> {
        let start = self.pos;
        if self.peek() == Some('r') && self.peek_second() == Some('#') {
            self.bump();
            self.bump();
            let ident_start = self.pos;
            if self
                .peek()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            {
                self.bump();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        self.bump();
                    } else {
                        break;
                    }
                }
                let text = &self.source[ident_start..self.pos];
                if text == "_" {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        "`_` cannot be a raw identifier",
                    ));
                    return None;
                }
                return Some(TokenKind::Ident(text.to_string()));
            }
            self.errors.push(Diagnostic::error(
                Span::new(start, self.pos),
                "expected identifier after `r#`",
            ));
            return None;
        }
        self.bump();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                self.bump();
            } else {
                break;
            }
        }
        let text = &self.source[start..self.pos];
        Some(TokenKind::keyword(text).unwrap_or_else(|| TokenKind::Ident(text.to_string())))
    }

    fn lex_number(&mut self) -> Option<TokenKind> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == '_' {
                self.bump();
            } else {
                break;
            }
        }

        let mut is_float = false;
        // Avoid turning `t.0.1` tuple access into `t . 0.1`.
        if !self.prev_was_dot
            && self.peek() == Some('.')
            && self.peek_second().is_some_and(|c| c.is_ascii_digit())
        {
            is_float = true;
            self.bump();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() || c == '_' {
                    self.bump();
                } else {
                    break;
                }
            }
        }

        if !self.prev_was_dot && matches!(self.peek(), Some('e' | 'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            let exp_start = self.pos;
            let starts_with_digit = self.peek().is_some_and(|c| c.is_ascii_digit());
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() || c == '_' {
                    self.bump();
                } else {
                    break;
                }
            }
            if self.pos == exp_start || !starts_with_digit {
                self.errors.push(Diagnostic::error(
                    Span::new(start, self.pos),
                    "expected digits in float exponent",
                ));
                return None;
            }
        }

        let clean: String = self.source[start..self.pos]
            .chars()
            .filter(|&c| c != '_')
            .collect();
        if is_float {
            match clean.parse::<f64>() {
                Ok(v) if v.is_finite() => Some(TokenKind::FloatLit(v)),
                Ok(_) => {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        "float literal overflows `f64`",
                    ));
                    None
                }
                Err(e) => {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        format!("invalid float literal: {e}"),
                    ));
                    None
                }
            }
        } else {
            match clean.parse::<i64>() {
                Ok(v) => Some(TokenKind::IntLit(v)),
                Err(e) => {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        format!("invalid integer literal: {e}"),
                    ));
                    None
                }
            }
        }
    }

    fn lex_string(&mut self) -> Option<TokenKind> {
        let start = self.pos;
        self.bump(); // opening quote
        let mut out = String::new();
        while let Some(c) = self.bump() {
            match c {
                '"' => return Some(TokenKind::StringLit(out)),
                '\n' => {
                    let mut end = self.pos.saturating_sub(1);
                    if end > start && self.source.as_bytes()[end - 1] == b'\r' {
                        end -= 1;
                    }
                    self.errors.push(Diagnostic::error(
                        Span::new(start, end),
                        "unterminated string literal",
                    ));
                    return None;
                }
                '\\' => {
                    let Some(esc) = self.bump() else {
                        self.errors.push(Diagnostic::error(
                            Span::new(start, self.pos),
                            "unterminated escape sequence",
                        ));
                        return None;
                    };
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '0' => out.push('\0'),
                        'u' => {
                            if self.bump() != Some('{') {
                                self.errors.push(Diagnostic::error(
                                    Span::new(start, self.pos),
                                    "expected `{` after `\\u`",
                                ));
                                return None;
                            }
                            let hex_start = self.pos;
                            while let Some(hc) = self.peek() {
                                if hc == '}' {
                                    break;
                                }
                                self.bump();
                            }
                            let hex = &self.source[hex_start..self.pos];
                            if self.bump() != Some('}') {
                                self.errors.push(Diagnostic::error(
                                    Span::new(start, self.pos),
                                    "unterminated unicode escape",
                                ));
                                return None;
                            }
                            let parsed = if !hex.is_empty()
                                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                            } else {
                                None
                            };
                            match parsed {
                                Some(uc) => out.push(uc),
                                None => {
                                    self.errors.push(Diagnostic::error(
                                        Span::new(start, self.pos),
                                        format!("invalid unicode escape `\\u{{{hex}}}`"),
                                    ));
                                    return None;
                                }
                            }
                        }
                        other => {
                            self.errors.push(Diagnostic::error(
                                Span::new(start, self.pos),
                                format!("unknown escape sequence `\\{other}`"),
                            ));
                            return None;
                        }
                    }
                }
                other => out.push(other),
            }
        }
        self.errors.push(Diagnostic::error(
            Span::new(start, self.pos),
            "unterminated string literal",
        ));
        None
    }

    fn lex_punct(&mut self) -> Option<TokenKind> {
        let start = self.pos;
        let ch = self.bump()?;
        let kind = match ch {
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            ',' => TokenKind::Comma,
            ';' => TokenKind::Semi,
            '\\' => TokenKind::Backslash,
            '@' => TokenKind::At,
            '+' => TokenKind::Plus,
            '*' => TokenKind::Star,
            '/' => TokenKind::Slash,
            '%' => TokenKind::Percent,
            ':' => {
                if self.peek() == Some(':') {
                    self.bump();
                    TokenKind::ColonColon
                } else {
                    TokenKind::Colon
                }
            }
            '.' => {
                if self.peek() == Some('.') {
                    self.bump();
                    if self.peek() == Some('=') {
                        self.bump();
                        TokenKind::DotDotEq
                    } else {
                        TokenKind::DotDot
                    }
                } else {
                    TokenKind::Dot
                }
            }
            '-' => {
                if self.peek() == Some('>') {
                    self.bump();
                    TokenKind::Arrow
                } else {
                    TokenKind::Minus
                }
            }
            '=' => match self.peek() {
                Some('=') => {
                    self.bump();
                    TokenKind::EqEq
                }
                Some('>') => {
                    self.bump();
                    TokenKind::FatArrow
                }
                _ => TokenKind::Eq,
            },
            '!' => {
                if self.peek() == Some('=') {
                    self.bump();
                    TokenKind::BangEq
                } else {
                    TokenKind::Bang
                }
            }
            '<' => {
                if self.peek() == Some('=') {
                    self.bump();
                    TokenKind::LtEq
                } else {
                    TokenKind::Lt
                }
            }
            '>' => {
                if self.peek() == Some('=') {
                    self.bump();
                    TokenKind::GtEq
                } else {
                    TokenKind::Gt
                }
            }
            '&' => {
                if self.peek() == Some('&') {
                    self.bump();
                    TokenKind::AndAnd
                } else {
                    TokenKind::Amp
                }
            }
            '|' => {
                if self.peek() == Some('|') {
                    self.bump();
                    TokenKind::OrOr
                } else {
                    TokenKind::Pipe
                }
            }
            '?' => {
                if self.peek() == Some('?') {
                    self.bump();
                    TokenKind::QuestionQuestion
                } else {
                    self.errors.push(Diagnostic::error(
                        Span::new(start, self.pos),
                        "unexpected `?`; did you mean `??`?",
                    ));
                    return None;
                }
            }
            other => {
                self.errors.push(Diagnostic::error(
                    Span::new(start, self.pos),
                    format!("unexpected character `{other}`"),
                ));
                return None;
            }
        };
        Some(kind)
    }
}

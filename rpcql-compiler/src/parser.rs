use crate::ast::*;
use crate::diag::{CompileResult, Diagnostic};
use crate::token::{Token, TokenKind};
use rpcql_core::{BinOp, Literal, SortDir, Span, Spanned, UnOp, UnknownsOrder};

/// Output of [`parse_lossy`], retaining the partially recovered AST even when syntax errors occur.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseOutput {
    pub program: Program,
    pub errors: Vec<Diagnostic>,
}

pub fn parse(tokens: Vec<Token>) -> CompileResult<Program> {
    let out = parse_lossy(tokens);
    if out.errors.is_empty() {
        Ok(out.program)
    } else {
        Err(out.errors)
    }
}

pub fn parse_lossy(tokens: Vec<Token>) -> ParseOutput {
    let mut parser = Parser {
        tokens,
        pos: 0,
        errors: Vec::new(),
        suppress_errors: false,
    };
    let program = parser.parse_program();
    ParseOutput {
        program,
        errors: parser.errors,
    }
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    errors: Vec<Diagnostic>,
    suppress_errors: bool,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("tokens must end with Eof"))
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens
            .get(self.pos + offset)
            .unwrap_or_else(|| self.tokens.last().expect("tokens must end with Eof"))
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.peek().kind
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if !matches!(tok.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, kind: &TokenKind) -> Option<Token> {
        if self.at(kind) {
            Some(self.bump())
        } else {
            None
        }
    }

    fn error(&mut self, span: Span, msg: impl Into<String>) {
        if !self.suppress_errors {
            self.errors.push(Diagnostic::error(span, msg));
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> Option<Token> {
        if self.at(kind) {
            Some(self.bump())
        } else {
            let tok = self.peek().clone();
            self.error(
                tok.span,
                format!("expected {}, found {}", kind.describe(), tok.kind.describe()),
            );
            None
        }
    }

    fn expect_ident(&mut self) -> Option<Ident> {
        match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                let tok = self.bump();
                Some(Spanned::new(name, tok.span))
            }
            _ => {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!("expected identifier, found {}", tok.kind.describe()),
                );
                None
            }
        }
    }

    fn expect_field_selector(&mut self) -> Option<Ident> {
        let colon = self.expect(&TokenKind::Colon)?;
        let ident = self.expect_ident()?;
        if colon.span.end != ident.span.start {
            self.error(
                colon.span.merge(ident.span),
                "whitespace is not allowed between `:` and field name in field selector",
            );
        }
        Some(ident)
    }

    fn collect_doc_comments(&mut self) -> (Option<String>, Option<Span>) {
        let mut lines = Vec::new();
        let mut span: Option<Span> = None;
        while let TokenKind::DocComment(line) = self.peek_kind().clone() {
            let tok = self.bump();
            span = Some(match span {
                Some(s) => s.merge(tok.span),
                None => tok.span,
            });
            lines.push(line);
        }
        if lines.is_empty() {
            (None, None)
        } else {
            (Some(lines.join("\n")), span)
        }
    }

    fn reject_stray_doc_comments(&mut self) {
        while let TokenKind::DocComment(_) = self.peek_kind() {
            let tok = self.bump();
            self.error(
                tok.span,
                "doc comment is only allowed on top-level declarations, struct fields, and enum variants",
            );
        }
    }

    fn parse_program(&mut self) -> Program {
        let mut items = Vec::new();
        while !self.at_eof() {
            let (doc, doc_span) = self.collect_doc_comments();
            if self.at_eof() {
                if let Some(span) = doc_span {
                    self.error(span, "stray doc comment at end of file");
                }
                break;
            }
            let start_pos = self.pos;
            let item = match self.peek_kind() {
                TokenKind::Import => {
                    if let Some(span) = doc_span {
                        self.error(span, "doc comments are not allowed on `import` declarations");
                    }
                    self.parse_import().map(Item::Import)
                }
                TokenKind::Type => self.parse_type_alias(doc).map(Item::TypeAlias),
                TokenKind::Struct => self.parse_struct(doc).map(Item::Struct),
                TokenKind::Enum => self.parse_enum(doc).map(Item::Enum),
                TokenKind::Fn => self.parse_fn(doc).map(Item::Fn),
                TokenKind::Query => self.parse_query(doc).map(Item::Query),
                TokenKind::Modify => self.parse_modify(doc).map(Item::Modify),
                TokenKind::Suite => self.parse_suite(doc).map(Item::Suite),
                _ => {
                    let tok = self.bump();
                    self.error(
                        tok.span,
                        format!(
                            "expected top-level declaration (`import`, `type`, `struct`, `enum`, `fn`, `query`, `modify`, or `suite`), found {}",
                            tok.kind.describe()
                        ),
                    );
                    None
                }
            };
            if let Some(item) = item {
                items.push(item);
            } else if self.pos == start_pos {
                self.bump();
            } else {
                self.sync_to_item();
            }
        }
        Program { items }
    }

    fn sync_to_item(&mut self) {
        while !self.at_eof()
            && !matches!(
                self.peek_kind(),
                TokenKind::Import
                    | TokenKind::Type
                    | TokenKind::Struct
                    | TokenKind::Enum
                    | TokenKind::Fn
                    | TokenKind::Query
                    | TokenKind::Modify
                    | TokenKind::Suite
                    | TokenKind::DocComment(_)
            )
        {
            self.bump();
        }
    }

    fn parse_import(&mut self) -> Option<ImportDecl> {
        let start = self.expect(&TokenKind::Import)?.span;
        if self.eat(&TokenKind::Schema).is_some() {
            self.expect(&TokenKind::ColonColon)?;
            if let Some(star) = self.eat(&TokenKind::Star) {
                self.error(
                    star.span,
                    "wildcard imports (`import schema::*;`) are not supported; use explicit `import schema::<table>;` or inline `schema::<table>`",
                );
                if matches!(self.peek_kind(), TokenKind::Ident(s) if s == "as") {
                    self.bump();
                    if matches!(self.peek_kind(), TokenKind::Ident(_)) {
                        self.bump();
                    }
                }
                self.eat(&TokenKind::Semi);
                return None;
            }
            let name = self.expect_ident()?;
            let end = self.expect(&TokenKind::Semi)?.span;
            return Some(ImportDecl::Table {
                name,
                span: start.merge(end),
            });
        }
        let mut segments = vec![self.expect_ident()?];
        while self.eat(&TokenKind::ColonColon).is_some() {
            if let Some(star) = self.eat(&TokenKind::Star) {
                self.error(
                    star.span,
                    "wildcard imports are not supported; import specific modules, symbols, or tables explicitly",
                );
                self.eat(&TokenKind::Semi);
                return None;
            }
            segments.push(self.expect_ident()?);
        }
        let alias = if matches!(self.peek_kind(), TokenKind::Ident(s) if s == "as") {
            self.bump();
            Some(self.expect_ident()?)
        } else {
            None
        };
        let end = self.expect(&TokenKind::Semi)?.span;
        Some(ImportDecl::ModuleOrSymbol {
            path: TypePath { segments },
            alias,
            span: start.merge(end),
        })
    }

    fn parse_type_params(&mut self) -> Option<Vec<Ident>> {
        if self.eat(&TokenKind::Lt).is_none() {
            return Some(Vec::new());
        }
        let mut params = Vec::new();
        while !self.at(&TokenKind::Gt) && !self.at_eof() {
            params.push(self.expect_ident()?);
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(&TokenKind::Gt)?;
        Some(params)
    }

    fn parse_type_alias(&mut self, doc: Option<String>) -> Option<TypeAliasDecl> {
        let start = self.expect(&TokenKind::Type)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(&TokenKind::Eq)?;
        let ty = self.parse_type_expr()?;
        let end = self.expect(&TokenKind::Semi)?.span;
        Some(TypeAliasDecl {
            doc,
            name,
            type_params,
            ty,
            span: start.merge(end),
        })
    }

    fn parse_struct_fields(&mut self) -> Option<(Vec<StructField>, Span)> {
        self.expect(&TokenKind::LBrace)?;
        let mut fields = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let (doc, doc_span) = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) {
                if let Some(span) = doc_span {
                    self.error(span, "stray doc comment before `}`");
                }
                break;
            }
            let name = self.expect_ident()?;
            self.expect(&TokenKind::Colon)?;
            let ty = self.parse_type_expr()?;
            let span = name.span.merge(ty.span);
            fields.push(StructField {
                doc,
                name,
                ty,
                span,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some((fields, end))
    }

    fn parse_struct(&mut self, doc: Option<String>) -> Option<StructDecl> {
        let start = self.expect(&TokenKind::Struct)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let (fields, end) = self.parse_struct_fields()?;
        Some(StructDecl {
            doc,
            name,
            type_params,
            fields,
            span: start.merge(end),
        })
    }

    fn parse_enum(&mut self, doc: Option<String>) -> Option<EnumDecl> {
        let start = self.expect(&TokenKind::Enum)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(&TokenKind::LBrace)?;
        let mut variants = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let (vdoc, vdoc_span) = self.collect_doc_comments();
            if self.at(&TokenKind::RBrace) {
                if let Some(span) = vdoc_span {
                    self.error(span, "stray doc comment before `}`");
                }
                break;
            }
            let vname = self.expect_ident()?;
            let (kind, vend) = if self.eat(&TokenKind::LParen).is_some() {
                let mut tys = Vec::new();
                while !self.at(&TokenKind::RParen) && !self.at_eof() {
                    tys.push(self.parse_type_expr()?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RParen)?.span;
                (EnumVariantKind::Tuple(tys), end)
            } else if self.at(&TokenKind::LBrace) {
                let (fields, end) = self.parse_struct_fields()?;
                (EnumVariantKind::Struct(fields), end)
            } else {
                (EnumVariantKind::Unit, vname.span)
            };
            let span = vname.span.merge(vend);
            variants.push(EnumVariant {
                doc: vdoc,
                name: vname,
                kind,
                span,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some(EnumDecl {
            doc,
            name,
            type_params,
            variants,
            span: start.merge(end),
        })
    }

    fn parse_param_list(&mut self) -> Option<Vec<Param>> {
        self.expect(&TokenKind::LParen)?;
        let mut params = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let pattern = self.parse_irrefutable_pattern()?;
            self.expect(&TokenKind::Colon)?;
            let ty = self.parse_type_expr()?;
            let span = pattern.span.merge(ty.span);
            params.push(Param { pattern, ty, span });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Some(params)
    }

    fn parse_fn(&mut self, doc: Option<String>) -> Option<FnDecl> {
        let start = self.expect(&TokenKind::Fn)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let params = self.parse_param_list()?;
        let ret_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type_expr_before_block()?)
        } else {
            None
        };
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Some(FnDecl {
            doc,
            name,
            type_params,
            params,
            ret_type,
            body,
            span,
        })
    }

    fn parse_query(&mut self, doc: Option<String>) -> Option<QueryDecl> {
        let start = self.expect(&TokenKind::Query)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let params = self.parse_param_list()?;
        let ret_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type_expr_before_block()?)
        } else {
            None
        };
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Some(QueryDecl {
            doc,
            name,
            type_params,
            params,
            ret_type,
            body,
            span,
        })
    }

    fn parse_modify(&mut self, doc: Option<String>) -> Option<ModifyDecl> {
        let start = self.expect(&TokenKind::Modify)?.span;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let params = self.parse_param_list()?;
        let ret_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type_expr_before_block()?)
        } else {
            None
        };
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Some(ModifyDecl {
            doc,
            name,
            type_params,
            params,
            ret_type,
            body,
            span,
        })
    }

    // ---- Types ----

    fn parse_type_expr(&mut self) -> Option<TypeExpr> {
        self.parse_type_expr_inner(false)
    }

    /// Parses a type expression immediately preceding a `{ ... }` block body, so
    /// trailing `{ ... }` is only treated as a record type update when another `{`
    /// follows its matching `}`.
    fn parse_type_expr_before_block(&mut self) -> Option<TypeExpr> {
        self.parse_type_expr_inner(true)
    }

    fn parse_type_expr_inner(&mut self, before_block: bool) -> Option<TypeExpr> {
        match self.peek_kind() {
            TokenKind::Fn => {
                let start = self.bump().span;
                self.expect(&TokenKind::LParen)?;
                let mut params = Vec::new();
                while !self.at(&TokenKind::RParen) && !self.at_eof() {
                    params.push(self.parse_type_expr()?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                self.expect(&TokenKind::Arrow)?;
                let ret = self.parse_type_expr_inner(before_block)?;
                let span = start.merge(ret.span);
                Some(TypeExpr {
                    kind: TypeExprKind::Fn {
                        params,
                        ret: Box::new(ret),
                    },
                    span,
                })
            }
            TokenKind::Backslash => {
                let start = self.bump().span;
                let param = self.parse_type_expr()?;
                self.expect(&TokenKind::Arrow)?;
                let ret = self.parse_type_expr_inner(before_block)?;
                let span = start.merge(ret.span);
                Some(TypeExpr {
                    kind: TypeExprKind::Callback {
                        param: Box::new(param),
                        ret: Box::new(ret),
                    },
                    span,
                })
            }
            TokenKind::Rel => {
                let start = self.bump().span;
                let inner = self.parse_postfix_type(before_block)?;
                let span = start.merge(inner.span);
                Some(TypeExpr {
                    kind: TypeExprKind::Rel(Box::new(inner)),
                    span,
                })
            }
            TokenKind::Mod => {
                let start = self.bump().span;
                let inner = if self.at(&TokenKind::Rel) {
                    self.parse_type_expr_inner(before_block)?
                } else {
                    self.parse_postfix_type(before_block)?
                };
                let span = start.merge(inner.span);
                Some(TypeExpr {
                    kind: TypeExprKind::Mod(Box::new(inner)),
                    span,
                })
            }
            TokenKind::Star => {
                let start = self.bump().span;
                let inner = self.parse_type_expr_inner(before_block)?;
                let span = start.merge(inner.span);
                Some(TypeExpr {
                    kind: TypeExprKind::Ptr(Box::new(inner)),
                    span,
                })
            }
            _ => self.parse_postfix_type(before_block),
        }
    }

    fn brace_group_followed_by_lbrace(&self) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = self.pos;
        while let Some(tok) = self.tokens.get(i) {
            match tok.kind {
                TokenKind::LBrace => depth += 1,
                TokenKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return self
                            .tokens
                            .get(i + 1)
                            .is_some_and(|next| matches!(next.kind, TokenKind::LBrace));
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn parse_postfix_type(&mut self, before_block: bool) -> Option<TypeExpr> {
        let mut ty = self.parse_primary_type()?;
        while self.at(&TokenKind::LBrace) && (!before_block || self.brace_group_followed_by_lbrace())
        {
            let (clauses, end) = self.parse_record_type_update()?;
            let span = ty.span.merge(end);
            ty = TypeExpr {
                kind: TypeExprKind::RecordUpdate {
                    base: Box::new(ty),
                    clauses,
                },
                span,
            };
        }
        Some(ty)
    }

    fn parse_primary_type(&mut self) -> Option<TypeExpr> {
        match self.peek_kind().clone() {
            TokenKind::Typeof => {
                let start = self.bump().span;
                self.expect(&TokenKind::LParen)?;
                let expr = self.parse_expr(false)?;
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(TypeExpr {
                    kind: TypeExprKind::Typeof(Box::new(expr)),
                    span: start.merge(end),
                })
            }
            TokenKind::Ident(ref s)
                if s == "rowof" && matches!(self.peek_at(1).kind, TokenKind::LParen) =>
            {
                let start = self.bump().span;
                self.expect(&TokenKind::LParen)?;
                let expr = self.parse_expr(false)?;
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(TypeExpr {
                    kind: TypeExprKind::Rowof(Box::new(expr)),
                    span: start.merge(end),
                })
            }
            TokenKind::Ident(_) => {
                let path = self.parse_type_path()?;
                let start = path.span();
                let mut end = start;
                let mut args = Vec::new();
                if self.eat(&TokenKind::Lt).is_some() {
                    while !self.at(&TokenKind::Gt) && !self.at_eof() {
                        args.push(self.parse_type_expr()?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    end = self.expect(&TokenKind::Gt)?.span;
                }
                let span = start.merge(end);
                Some(TypeExpr {
                    kind: TypeExprKind::Named { path, args },
                    span,
                })
            }
            TokenKind::LBrace => {
                let start = self.bump().span;
                let mut fields = Vec::new();
                while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                    let name = self.expect_ident()?;
                    self.expect(&TokenKind::Colon)?;
                    let ty = self.parse_type_expr()?;
                    fields.push((name, ty));
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RBrace)?.span;
                Some(TypeExpr {
                    kind: TypeExprKind::Record(fields),
                    span: start.merge(end),
                })
            }
            TokenKind::LParen => {
                let start = self.bump().span;
                if let Some(end) = self.eat(&TokenKind::RParen) {
                    return Some(TypeExpr {
                        kind: TypeExprKind::Unit,
                        span: start.merge(end.span),
                    });
                }
                let first = self.parse_type_expr()?;
                if self.eat(&TokenKind::Comma).is_some() {
                    let mut items = vec![first];
                    while !self.at(&TokenKind::RParen) && !self.at_eof() {
                        items.push(self.parse_type_expr()?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(TypeExpr {
                        kind: TypeExprKind::Tuple(items),
                        span: start.merge(end),
                    })
                } else {
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(TypeExpr {
                        kind: first.kind,
                        span: start.merge(end),
                    })
                }
            }
            _ => {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!("expected type expression, found {}", tok.kind.describe()),
                );
                None
            }
        }
    }

    fn parse_record_type_update(&mut self) -> Option<(Vec<RecordTypeClause>, Span)> {
        self.expect(&TokenKind::LBrace)?;
        let mut clauses = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            if self.eat(&TokenKind::Minus).is_some() {
                let name = self.expect_ident()?;
                clauses.push(RecordTypeClause::Remove(name));
            } else {
                let name = self.expect_ident()?;
                if self.eat(&TokenKind::FatArrow).is_some() {
                    let to = self.expect_ident()?;
                    clauses.push(RecordTypeClause::Rename { from: name, to });
                } else {
                    self.expect(&TokenKind::Colon)?;
                    let ty = self.parse_type_expr()?;
                    clauses.push(RecordTypeClause::Assign { name, ty });
                }
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some((clauses, end))
    }

    // ---- Patterns ----

    fn parse_type_path(&mut self) -> Option<TypePath> {
        let mut segments = vec![self.expect_ident()?];
        while self.eat(&TokenKind::ColonColon).is_some() {
            segments.push(self.expect_ident()?);
        }
        Some(TypePath { segments })
    }

    fn parse_irrefutable_pattern(&mut self) -> Option<Pattern> {
        let pat = self.parse_match_pattern()?;
        self.check_irrefutable(&pat);
        Some(pat)
    }

    fn check_irrefutable(&mut self, pat: &Pattern) {
        match &pat.kind {
            PatternKind::Wildcard
            | PatternKind::Binding(_)
            | PatternKind::Literal(Literal::Unit) => {}
            PatternKind::Tuple(elems) => {
                for e in elems {
                    self.check_irrefutable(e);
                }
            }
            PatternKind::StructOrVariant { fields, .. } => {
                for f in fields {
                    if let Some(sub) = &f.pattern {
                        self.check_irrefutable(sub);
                    }
                }
            }
            _ => {
                self.error(
                    pat.span,
                    "refutable pattern is not allowed here; use `match`, `if let`, or `let ... else`",
                );
            }
        }
    }

    fn parse_match_pattern(&mut self) -> Option<Pattern> {
        let first = self.parse_single_pattern()?;
        if !self.at(&TokenKind::Pipe) {
            return Some(first);
        }
        let start = first.span;
        let mut pats = vec![first];
        while self.eat(&TokenKind::Pipe).is_some() {
            pats.push(self.parse_single_pattern()?);
        }
        let span = start.merge(pats.last().unwrap().span);
        Some(Pattern {
            kind: PatternKind::Or(pats),
            span,
        })
    }

    fn parse_single_pattern(&mut self) -> Option<Pattern> {
        match self.peek_kind().clone() {
            TokenKind::Ident(ref s) if s == "_" && !matches!(self.peek_at(1).kind, TokenKind::ColonColon | TokenKind::LBrace) => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Wildcard,
                    span: tok.span,
                })
            }
            TokenKind::Ident(_) => {
                let path = self.parse_type_path()?;
                let pspan = path.span();
                if self.eat(&TokenKind::LParen).is_some() {
                    let mut elems = Vec::new();
                    while !self.at(&TokenKind::RParen) && !self.at_eof() {
                        elems.push(self.parse_match_pattern()?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Pattern {
                        kind: PatternKind::TupleVariant { path, elems },
                        span: pspan.merge(end),
                    })
                } else if self.eat(&TokenKind::LBrace).is_some() {
                    let mut fields = Vec::new();
                    let mut rest = false;
                    while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                        if self.eat(&TokenKind::DotDot).is_some() {
                            rest = true;
                            self.eat(&TokenKind::Comma);
                            break;
                        }
                        let fname = self.expect_ident()?;
                        let (sub, fend) = if self.eat(&TokenKind::Colon).is_some() {
                            let sub = self.parse_match_pattern()?;
                            let fend = sub.span;
                            (Some(sub), fend)
                        } else {
                            (None, fname.span)
                        };
                        let fspan = fname.span.merge(fend);
                        fields.push(StructPatternField {
                            name: fname,
                            pattern: sub,
                            span: fspan,
                        });
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RBrace)?.span;
                    Some(Pattern {
                        kind: PatternKind::StructOrVariant { path, fields, rest },
                        span: pspan.merge(end),
                    })
                } else if !path.is_single() {
                    Some(Pattern {
                        kind: PatternKind::UnitVariant(path),
                        span: pspan,
                    })
                } else {
                    Some(Pattern {
                        kind: PatternKind::Binding(path.segments.into_iter().next().unwrap()),
                        span: pspan,
                    })
                }
            }
            TokenKind::Minus => {
                let start = self.bump().span;
                match self.peek_kind().clone() {
                    TokenKind::IntLit(v) => {
                        let tok = self.bump();
                        Some(Pattern {
                            kind: PatternKind::Literal(Literal::Int(-v)),
                            span: start.merge(tok.span),
                        })
                    }
                    TokenKind::FloatLit(v) => {
                        let tok = self.bump();
                        Some(Pattern {
                            kind: PatternKind::Literal(Literal::Float(-v)),
                            span: start.merge(tok.span),
                        })
                    }
                    _ => {
                        let tok = self.peek().clone();
                        self.error(tok.span, "expected numeric literal after `-` in pattern");
                        None
                    }
                }
            }
            TokenKind::IntLit(v) => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::Int(v)),
                    span: tok.span,
                })
            }
            TokenKind::FloatLit(v) => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::Float(v)),
                    span: tok.span,
                })
            }
            TokenKind::StringLit(v) => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::String(v)),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::Bool(true)),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::Bool(false)),
                    span: tok.span,
                })
            }
            TokenKind::Unknown => {
                let tok = self.bump();
                Some(Pattern {
                    kind: PatternKind::Literal(Literal::Unknown),
                    span: tok.span,
                })
            }
            TokenKind::LParen => {
                let start = self.bump().span;
                if let Some(end) = self.eat(&TokenKind::RParen) {
                    return Some(Pattern {
                        kind: PatternKind::Literal(Literal::Unit),
                        span: start.merge(end.span),
                    });
                }
                let first = self.parse_match_pattern()?;
                if self.eat(&TokenKind::Comma).is_some() {
                    let mut elems = vec![first];
                    while !self.at(&TokenKind::RParen) && !self.at_eof() {
                        elems.push(self.parse_match_pattern()?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Pattern {
                        kind: PatternKind::Tuple(elems),
                        span: start.merge(end),
                    })
                } else {
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Pattern {
                        kind: first.kind,
                        span: start.merge(end),
                    })
                }
            }
            _ => {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!("expected pattern, found {}", tok.kind.describe()),
                );
                None
            }
        }
    }

    // ---- Statements & Blocks ----

    fn parse_block(&mut self) -> Option<Block> {
        let start = self.expect(&TokenKind::LBrace)?.span;
        let mut stmts = Vec::new();
        let mut tail = None;
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.reject_stray_doc_comments();
            if self.at(&TokenKind::RBrace) {
                break;
            }
            match self.peek_kind() {
                TokenKind::Semi => {
                    let tok = self.bump();
                    stmts.push(Stmt::Empty(tok.span));
                }
                TokenKind::Import => {
                    if let Some(imp) = self.parse_import() {
                        stmts.push(Stmt::Import(imp));
                    } else {
                        self.sync_stmt();
                    }
                }
                TokenKind::Ident(s)
                    if s == "seed"
                        && matches!(self.peek_at(1).kind, TokenKind::Ident(_))
                        && matches!(self.peek_at(2).kind, TokenKind::LBrace) =>
                {
                    let seed_start = self.bump().span;
                    if let Some(mut seed) = self.parse_seed_table_block() {
                        let end = self.eat(&TokenKind::Semi).map_or(seed.span, |t| t.span);
                        seed.span = seed_start.merge(end);
                        stmts.push(Stmt::Seed(seed));
                    } else {
                        self.sync_stmt();
                    }
                }
                TokenKind::Let | TokenKind::Var => {
                    if let Some(stmt) = self.parse_let_or_var() {
                        stmts.push(stmt);
                    } else {
                        self.sync_stmt();
                    }
                }
                TokenKind::Return => {
                    let s = self.bump().span;
                    let value = if self.at(&TokenKind::Semi) {
                        None
                    } else {
                        Some(self.parse_expr(false)?)
                    };
                    let end = self.expect(&TokenKind::Semi)?.span;
                    stmts.push(Stmt::Return {
                        value,
                        span: s.merge(end),
                    });
                }
                TokenKind::Break => {
                    let s = self.bump().span;
                    let end = self.expect(&TokenKind::Semi)?.span;
                    stmts.push(Stmt::Break(s.merge(end)));
                }
                TokenKind::Continue => {
                    let s = self.bump().span;
                    let end = self.expect(&TokenKind::Semi)?.span;
                    stmts.push(Stmt::Continue(s.merge(end)));
                }
                _ => {
                    let expr = match self.parse_expr(false) {
                        Some(e) => e,
                        None => {
                            self.sync_stmt();
                            continue;
                        }
                    };
                    if self.eat(&TokenKind::Eq).is_some() {
                        let value = self.parse_expr(false)?;
                        let end = self.expect(&TokenKind::Semi)?.span;
                        if let Some(target) = expr_to_lvalue(&expr) {
                            stmts.push(Stmt::Assign {
                                target,
                                value,
                                span: expr.span.merge(end),
                            });
                        } else {
                            self.error(expr.span, "invalid assignment target");
                        }
                    } else if let Some(semi) = self.eat(&TokenKind::Semi) {
                        let span = expr.span.merge(semi.span);
                        stmts.push(Stmt::Expr {
                            expr,
                            has_semi: true,
                            span,
                        });
                    } else if self.at(&TokenKind::RBrace) || self.at_eof() {
                        tail = Some(Box::new(expr));
                        break;
                    } else if expr.is_block_like() {
                        let span = expr.span;
                        stmts.push(Stmt::Expr {
                            expr,
                            has_semi: false,
                            span,
                        });
                    } else {
                        let tok = self.peek().clone();
                        self.error(
                            tok.span,
                            format!("expected `;` or `}}`, found {}", tok.kind.describe()),
                        );
                        self.sync_stmt();
                    }
                }
            }
        }
        let end = self
            .expect(&TokenKind::RBrace)
            .map_or_else(|| self.peek().span, |t| t.span);
        Some(Block {
            stmts,
            tail,
            span: start.merge(end),
        })
    }

    fn sync_stmt(&mut self) {
        while !self.at_eof() && !self.at(&TokenKind::Semi) && !self.at(&TokenKind::RBrace) {
            self.bump();
        }
        self.eat(&TokenKind::Semi);
    }

    fn parse_let_or_var(&mut self) -> Option<Stmt> {
        let kw = self.bump();
        let mutable = matches!(kw.kind, TokenKind::Var);
        let pattern = if mutable {
            self.parse_irrefutable_pattern()?
        } else {
            self.parse_match_pattern()?
        };
        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type_expr()?)
        } else {
            None
        };
        self.expect(&TokenKind::Eq)?;
        let val_was_paren = self.at(&TokenKind::LParen);
        let value = self.parse_expr(false)?;
        if !mutable && self.eat(&TokenKind::Else).is_some() {
            if !val_was_paren && value.is_block_like() {
                self.error(
                    value.span,
                    "initializer of `let ... else` cannot be an unparenthesized block expression",
                );
            }
            let else_block = self.parse_block()?;
            let end = self.expect(&TokenKind::Semi)?.span;
            Some(Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                span: kw.span.merge(end),
            })
        } else {
            if !mutable {
                self.check_irrefutable(&pattern);
            }
            let end = self.expect(&TokenKind::Semi)?.span;
            Some(Stmt::Let {
                pattern,
                ty,
                value,
                mutable,
                span: kw.span.merge(end),
            })
        }
    }

    // ---- Script Expressions ----

    fn parse_expr(&mut self, no_brace: bool) -> Option<Expr> {
        match self.peek_kind() {
            TokenKind::If => self.parse_if_expr(),
            TokenKind::Match => self.parse_match_expr(),
            TokenKind::While => self.parse_while_expr(),
            TokenKind::For => self.parse_for_expr(),
            // Single `{ ident }` without `:` or `,` remains a `Block` so `let v = { x };` works;
            // a one-field shorthand record literal in script expression position uses `{ ident, }`.
            TokenKind::LBrace
                if matches!(self.peek_at(1).kind, TokenKind::Ident(_))
                    && matches!(self.peek_at(2).kind, TokenKind::Colon | TokenKind::Comma) =>
            {
                let (fields, span) = self.parse_record_lit_expr()?;
                Some(Expr {
                    kind: ExprKind::RecordLit(fields),
                    span,
                })
            }
            TokenKind::LBrace => {
                let block = self.parse_block()?;
                let span = block.span;
                Some(Expr {
                    kind: ExprKind::Block(block),
                    span,
                })
            }
            TokenKind::Fn => self.parse_script_lambda(),
            TokenKind::Backslash => {
                let cb = self.parse_query_callback()?;
                let span = cb.span;
                Some(Expr {
                    kind: ExprKind::QueryCallback(cb),
                    span,
                })
            }
            _ => self.parse_or_expr(no_brace).map(|(expr, _)| expr),
        }
    }

    fn parse_if_expr(&mut self) -> Option<Expr> {
        let start = self.expect(&TokenKind::If)?.span;
        if self.eat(&TokenKind::Let).is_some() {
            let pattern = self.parse_match_pattern()?;
            self.expect(&TokenKind::Eq)?;
            let value = self.parse_expr(true)?;
            let then_block = self.parse_block()?;
            let (else_expr, end) = self.parse_else_clause(then_block.span)?;
            Some(Expr {
                kind: ExprKind::IfLet {
                    pattern,
                    value: Box::new(value),
                    then_block,
                    else_expr: else_expr.map(Box::new),
                },
                span: start.merge(end),
            })
        } else {
            let cond = self.parse_expr(true)?;
            let then_block = self.parse_block()?;
            let (else_expr, end) = self.parse_else_clause(then_block.span)?;
            Some(Expr {
                kind: ExprKind::If {
                    cond: Box::new(cond),
                    then_block,
                    else_expr: else_expr.map(Box::new),
                },
                span: start.merge(end),
            })
        }
    }

    fn parse_else_clause(&mut self, default_end: Span) -> Option<(Option<Expr>, Span)> {
        if self.eat(&TokenKind::Else).is_none() {
            return Some((None, default_end));
        }
        let expr = if self.at(&TokenKind::If) {
            self.parse_if_expr()?
        } else {
            let block = self.parse_block()?;
            let span = block.span;
            Expr {
                kind: ExprKind::Block(block),
                span,
            }
        };
        let end = expr.span;
        Some((Some(expr), end))
    }

    fn parse_match_expr(&mut self) -> Option<Expr> {
        let start = self.expect(&TokenKind::Match)?.span;
        let scrutinee = self.parse_expr(true)?;
        self.expect(&TokenKind::LBrace)?;
        let mut arms = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let pattern = self.parse_match_pattern()?;
            let guard = if self.eat(&TokenKind::If).is_some() {
                Some(self.parse_expr(false)?)
            } else {
                None
            };
            self.expect(&TokenKind::FatArrow)?;
            let body = self.parse_expr(false)?;
            let span = pattern.span.merge(body.span);
            let needs_comma = !body.is_block_like();
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span,
            });
            if !self.at(&TokenKind::RBrace) {
                if needs_comma {
                    self.expect(&TokenKind::Comma)?;
                } else {
                    self.eat(&TokenKind::Comma);
                }
            } else {
                self.eat(&TokenKind::Comma);
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some(Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: start.merge(end),
        })
    }

    fn parse_while_expr(&mut self) -> Option<Expr> {
        let start = self.expect(&TokenKind::While)?.span;
        let cond = self.parse_expr(true)?;
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Some(Expr {
            kind: ExprKind::While {
                cond: Box::new(cond),
                body,
            },
            span,
        })
    }

    fn parse_for_expr(&mut self) -> Option<Expr> {
        let start = self.expect(&TokenKind::For)?.span;
        let pattern = self.parse_irrefutable_pattern()?;
        self.expect(&TokenKind::In)?;
        let iter = self.parse_expr(true)?;
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Some(Expr {
            kind: ExprKind::For {
                pattern,
                iter: Box::new(iter),
                body,
            },
            span,
        })
    }

    fn parse_script_lambda(&mut self) -> Option<Expr> {
        let start = self.expect(&TokenKind::Fn)?.span;
        self.expect(&TokenKind::LParen)?;
        let mut params = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let pattern = self.parse_irrefutable_pattern()?;
            let (ty, end) = if self.eat(&TokenKind::Colon).is_some() {
                let ty = self.parse_type_expr()?;
                let end = ty.span;
                (Some(ty), end)
            } else {
                (None, pattern.span)
            };
            let span = pattern.span.merge(end);
            params.push(LambdaParam { pattern, ty, span });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;

        let (ret_type, body) = if self.at(&TokenKind::LBrace) {
            let block = self.parse_block()?;
            let span = block.span;
            (
                None,
                Expr {
                    kind: ExprKind::Block(block),
                    span,
                },
            )
        } else {
            self.expect(&TokenKind::Arrow)?;
            // Speculatively check for `-> type_expr block`.
            let saved_pos = self.pos;
            let prev_suppress = self.suppress_errors;
            self.suppress_errors = true;
            let spec_ty = self
                .parse_type_expr_before_block()
                .filter(|_| self.at(&TokenKind::LBrace));
            self.suppress_errors = prev_suppress;

            if let Some(ty) = spec_ty {
                let brace_span = self.peek().span;
                let looks_like_struct_lit = matches!(
                    (&self.peek_at(1).kind, &self.peek_at(2).kind),
                    (TokenKind::Ident(_), TokenKind::Colon)
                );
                let errs_before = self.errors.len();
                let block_opt = self.parse_block();
                if looks_like_struct_lit
                    && (block_opt.is_none() || self.errors.len() > errs_before)
                {
                    self.error(
                        ty.span.merge(brace_span),
                        "hint: `-> Type { ... }` always parses as a return type followed by a block; write `-> { Type { ... } }` or `-> (Type { ... })` to return a struct literal",
                    );
                }
                let block = block_opt?;
                let span = block.span;
                (
                    Some(ty),
                    Expr {
                        kind: ExprKind::Block(block),
                        span,
                    },
                )
            } else {
                self.pos = saved_pos;
                (None, self.parse_expr(false)?)
            }
        };

        let span = start.merge(body.span);
        Some(Expr {
            kind: ExprKind::ScriptLambda {
                params,
                ret_type,
                body: Box::new(body),
            },
            span,
        })
    }

    fn parse_or_expr(&mut self, no_brace: bool) -> Option<(Expr, bool)> {
        let (mut left, mut is_coal) = self.parse_and_expr(no_brace)?;
        while let Some(op_tok) = self.eat(&TokenKind::OrOr) {
            let (right, r_coal) = self.parse_and_expr(no_brace)?;
            if is_coal || r_coal {
                self.error(
                    op_tok.span,
                    "cannot mix `??` with `||` without parentheses; add parentheses to clarify precedence",
                );
            }
            let span = left.span.merge(right.span);
            left = Expr {
                kind: ExprKind::Binary {
                    op: BinOp::Or,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
            is_coal = false;
        }
        Some((left, is_coal))
    }

    fn parse_and_expr(&mut self, no_brace: bool) -> Option<(Expr, bool)> {
        let (mut left, mut is_coal) = self.parse_cmp_expr(no_brace)?;
        while let Some(op_tok) = self.eat(&TokenKind::AndAnd) {
            let (right, r_coal) = self.parse_cmp_expr(no_brace)?;
            if is_coal || r_coal {
                self.error(
                    op_tok.span,
                    "cannot mix `??` with `&&` without parentheses; add parentheses to clarify precedence",
                );
            }
            let span = left.span.merge(right.span);
            left = Expr {
                kind: ExprKind::Binary {
                    op: BinOp::And,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
            is_coal = false;
        }
        Some((left, is_coal))
    }

    fn peek_cmp_op(&self) -> Option<BinOp> {
        match self.peek_kind() {
            TokenKind::EqEq => Some(BinOp::Eq),
            TokenKind::BangEq => Some(BinOp::Ne),
            TokenKind::Lt => Some(BinOp::Lt),
            TokenKind::LtEq => Some(BinOp::Le),
            TokenKind::Gt => Some(BinOp::Gt),
            TokenKind::GtEq => Some(BinOp::Ge),
            TokenKind::In => Some(BinOp::In),
            _ => None,
        }
    }

    fn parse_cmp_expr(&mut self, no_brace: bool) -> Option<(Expr, bool)> {
        let (left, l_coal) = self.parse_coalesce_expr(no_brace)?;
        if let Some(op) = self.peek_cmp_op() {
            let op_tok = self.bump();
            let (right, r_coal) = self.parse_coalesce_expr(no_brace)?;
            if l_coal || r_coal {
                self.error(
                    op_tok.span,
                    format!(
                        "cannot mix `??` with `{op}` without parentheses; add parentheses to clarify precedence"
                    ),
                );
            }
            let span = left.span.merge(right.span);
            Some((
                Expr {
                    kind: ExprKind::Binary {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    span,
                },
                false,
            ))
        } else {
            Some((left, l_coal))
        }
    }

    fn parse_coalesce_expr(&mut self, no_brace: bool) -> Option<(Expr, bool)> {
        let left = self.parse_add_expr(no_brace)?;
        if self.eat(&TokenKind::QuestionQuestion).is_some() {
            let (right, _) = self.parse_coalesce_expr(no_brace)?;
            let span = left.span.merge(right.span);
            Some((
                Expr {
                    kind: ExprKind::Binary {
                        op: BinOp::Coalesce,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    span,
                },
                true,
            ))
        } else {
            Some((left, false))
        }
    }

    fn parse_add_expr(&mut self, no_brace: bool) -> Option<Expr> {
        let mut left = self.parse_mul_expr(no_brace)?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let right = self.parse_mul_expr(no_brace)?;
            let span = left.span.merge(right.span);
            left = Expr {
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        Some(left)
    }

    fn parse_mul_expr(&mut self, no_brace: bool) -> Option<Expr> {
        let mut left = self.parse_unary_expr(no_brace)?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let right = self.parse_unary_expr(no_brace)?;
            let span = left.span.merge(right.span);
            left = Expr {
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        Some(left)
    }

    fn parse_unary_expr(&mut self, no_brace: bool) -> Option<Expr> {
        match self.peek_kind() {
            TokenKind::Bang => {
                let start = self.bump().span;
                let expr = self.parse_unary_expr(no_brace)?;
                let span = start.merge(expr.span);
                Some(Expr {
                    kind: ExprKind::Unary {
                        op: UnOp::Not,
                        expr: Box::new(expr),
                    },
                    span,
                })
            }
            TokenKind::Minus => {
                let start = self.bump().span;
                let expr = self.parse_unary_expr(no_brace)?;
                let span = start.merge(expr.span);
                Some(Expr {
                    kind: ExprKind::Unary {
                        op: UnOp::Neg,
                        expr: Box::new(expr),
                    },
                    span,
                })
            }
            TokenKind::Amp => {
                let start = self.bump().span;
                let expr = self.parse_unary_expr(no_brace)?;
                let span = start.merge(expr.span);
                Some(Expr {
                    kind: ExprKind::AddrOf(Box::new(expr)),
                    span,
                })
            }
            TokenKind::Star => {
                let start = self.bump().span;
                let expr = self.parse_unary_expr(no_brace)?;
                let span = start.merge(expr.span);
                Some(Expr {
                    kind: ExprKind::Deref(Box::new(expr)),
                    span,
                })
            }
            _ => self.parse_postfix_expr(no_brace),
        }
    }

    fn parse_postfix_expr(&mut self, no_brace: bool) -> Option<Expr> {
        let mut expr = self.parse_primary_expr(no_brace)?;
        loop {
            if self.eat(&TokenKind::LParen).is_some() {
                let mut args = Vec::new();
                while !self.at(&TokenKind::RParen) && !self.at_eof() {
                    args.push(self.parse_expr(false)?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RParen)?.span;
                let span = expr.span.merge(end);
                expr = Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(expr),
                        args,
                    },
                    span,
                };
            } else if let Some(dot_tok) = self.eat(&TokenKind::Dot) {
                match self.peek_kind().clone() {
                    TokenKind::IntLit(idx) if idx >= 0 => {
                        let tok = self.bump();
                        let span = expr.span.merge(tok.span);
                        expr = Expr {
                            kind: ExprKind::TupleAccess {
                                base: Box::new(expr),
                                index: idx as usize,
                                index_span: tok.span,
                            },
                            span,
                        };
                    }
                    TokenKind::Ident(name) => {
                        let tok = self.bump();
                        let ident = Spanned::new(name.clone(), tok.span);
                        if self.at(&TokenKind::LParen) {
                            let Some(op) = self.parse_rel_op_call(ident) else {
                                // Preserve the receiver for IDE features (e.g. signature help) and keep the enclosing node intact.
                                let cursor = Span::new(dot_tok.span.end, dot_tok.span.end);
                                expr = Expr {
                                    span: expr.span.merge(dot_tok.span),
                                    kind: ExprKind::FieldAccess {
                                        base: Box::new(expr),
                                        field: Spanned::new(String::new(), cursor),
                                    },
                                };
                                break;
                            };
                            let op_span = match &op {
                                RelOpCall::GroupBy { span, .. }
                                | RelOpCall::Aggregate { span, .. }
                                | RelOpCall::Window { span, .. }
                                | RelOpCall::Sort { span, .. }
                                | RelOpCall::Insert { span, .. }
                                | RelOpCall::OnConflict { span, .. }
                                | RelOpCall::Named { span, .. } => *span,
                            };
                            let span = expr.span.merge(op_span);
                            expr = Expr {
                                kind: ExprKind::RelOp {
                                    base: Box::new(expr),
                                    op,
                                },
                                span,
                            };
                        } else {
                            let span = expr.span.merge(ident.span);
                            expr = Expr {
                                kind: ExprKind::FieldAccess {
                                    base: Box::new(expr),
                                    field: ident,
                                },
                                span,
                            };
                        }
                    }
                    _ => {
                        let tok = self.peek().clone();
                        self.error(
                            tok.span,
                            format!(
                                "expected field name, relation operation, or tuple index after `.`, found {}",
                                tok.kind.describe()
                            ),
                        );
                        // Preserve the receiver for IDE dot-completion and keep the enclosing node intact.
                        let cursor = Span::new(dot_tok.span.end, dot_tok.span.end);
                        expr = Expr {
                            span: expr.span.merge(dot_tok.span),
                            kind: ExprKind::FieldAccess {
                                base: Box::new(expr),
                                field: Spanned::new(String::new(), cursor),
                            },
                        };
                        break;
                    }
                }
            } else {
                break;
            }
        }
        Some(expr)
    }

    fn parse_rel_op_call(&mut self, name: Ident) -> Option<RelOpCall> {
        let start = name.span;
        self.expect(&TokenKind::LParen)?;
        match name.node.as_str() {
            "group_by" => {
                let mut keys = Vec::new();
                while self.at(&TokenKind::Colon) {
                    keys.push(self.expect_field_selector()?);
                    self.expect(&TokenKind::Comma)?;
                }
                if keys.is_empty() {
                    let tok = self.peek().clone();
                    self.error(
                        tok.span,
                        "`group_by` requires at least one `:field` grouping key; use `aggregate` for whole-relation aggregation",
                    );
                }
                let proj = self.parse_query_callback()?;
                self.eat(&TokenKind::Comma);
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::GroupBy {
                    keys,
                    proj,
                    span: start.merge(end),
                })
            }
            "aggregate" => {
                let proj = self.parse_query_callback()?;
                self.eat(&TokenKind::Comma);
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::Aggregate {
                    proj,
                    span: start.merge(end),
                })
            }
            "window" => {
                let mut partition_by: Option<Vec<Ident>> = None;
                let mut order_by: Option<Vec<SortKey>> = None;
                let mut frame: Option<Spanned<rpcql_core::WindowFrame>> = None;
                let mut proj: Option<QueryCallback> = None;

                while !self.at(&TokenKind::RParen) && !self.at_eof() {
                    if self.at(&TokenKind::Backslash) {
                        proj = Some(self.parse_query_callback()?);
                        self.eat(&TokenKind::Comma);
                        break;
                    }
                    let clause_name = match self.peek_kind().clone() {
                        TokenKind::Ident(s)
                            if matches!(self.peek_at(1).kind, TokenKind::LParen) =>
                        {
                            s
                        }
                        _ => {
                            let tok = self.peek().clone();
                            self.error(
                                tok.span,
                                format!(
                                    "expected `partition(...)`, `sort(...)`, `rows(...)`, `range(...)`, or query callback `\\row -> ...`, found {}",
                                    tok.kind.describe()
                                ),
                            );
                            return None;
                        }
                    };
                    let clause_start = self.bump().span;
                    self.expect(&TokenKind::LParen)?;
                    match clause_name.as_str() {
                        "partition" => {
                            if partition_by.is_some() {
                                self.error(clause_start, "duplicate `partition(...)` clause in `window`");
                            }
                            let mut keys = Vec::new();
                            if self.at(&TokenKind::RParen) {
                                let tok = self.peek().clone();
                                self.error(tok.span, "`partition` requires at least one field selector");
                            }
                            while !self.at(&TokenKind::RParen) && !self.at_eof() {
                                keys.push(self.expect_field_selector()?);
                                if self.eat(&TokenKind::Comma).is_none() {
                                    break;
                                }
                            }
                            self.expect(&TokenKind::RParen)?;
                            partition_by = Some(keys);
                        }
                        "sort" => {
                            if order_by.is_some() {
                                self.error(clause_start, "duplicate `sort(...)` clause in `window`");
                            }
                            let keys = self.parse_sort_keys_inner()?;
                            self.expect(&TokenKind::RParen)?;
                            order_by = Some(keys);
                        }
                        "rows" | "range" => {
                            if frame.is_some() {
                                self.error(clause_start, "duplicate frame clause (`rows`/`range`) in `window`");
                            }
                            let mode = if clause_name == "rows" {
                                rpcql_core::WindowFrameMode::Rows
                            } else {
                                rpcql_core::WindowFrameMode::Range
                            };
                            let parsed_frame = self.parse_window_frame(mode)?;
                            let clause_end = self.expect(&TokenKind::RParen)?.span;
                            frame = Some(Spanned::new(parsed_frame, clause_start.merge(clause_end)));
                        }
                        other => {
                            self.error(
                                clause_start,
                                format!("unknown `window` clause `{other}`; expected `partition`, `sort`, `rows`, or `range`"),
                            );
                            return None;
                        }
                    }
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RParen)?.span;
                let Some(proj) = proj else {
                    self.error(start.merge(end), "`window` requires a trailing query callback `\\row -> ...`");
                    return None;
                };
                Some(RelOpCall::Window {
                    partition_by: partition_by.unwrap_or_default(),
                    order_by: order_by.unwrap_or_default(),
                    frame,
                    proj,
                    span: start.merge(end),
                })
            }
            "sort" => {
                let keys = self.parse_sort_keys_inner()?;
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::Sort {
                    keys,
                    span: start.merge(end),
                })
            }
            "insert" => {
                let source = if self.at(&TokenKind::LBrace) {
                    let (items, rec_span) = self.parse_record_lit_items()?;
                    InsertSource::Record {
                        items,
                        span: rec_span,
                    }
                } else {
                    let expr = self.parse_expr(false)?;
                    InsertSource::Expr(Box::new(expr))
                };
                self.eat(&TokenKind::Comma);
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::Insert {
                    source,
                    span: start.merge(end),
                })
            }
            "on_conflict" => {
                let mut target = Vec::new();
                while self.at(&TokenKind::Colon) {
                    target.push(self.expect_field_selector()?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let updater = if !self.at(&TokenKind::RParen) && !self.at_eof() {
                    let expr = self.parse_expr(false)?;
                    self.eat(&TokenKind::Comma);
                    Some(Box::new(expr))
                } else {
                    None
                };
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::OnConflict {
                    target,
                    updater,
                    span: start.merge(end),
                })
            }
            _ => {
                let mut args = Vec::new();
                while !self.at(&TokenKind::RParen) && !self.at_eof() {
                    args.push(self.parse_expr(false)?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RParen)?.span;
                Some(RelOpCall::Named {
                    name,
                    args,
                    span: start.merge(end),
                })
            }
        }
    }

    fn parse_primary_expr(&mut self, no_brace: bool) -> Option<Expr> {
        match self.peek_kind().clone() {
            TokenKind::IntLit(v) => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::Int(v)),
                    span: tok.span,
                })
            }
            TokenKind::FloatLit(v) => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::Float(v)),
                    span: tok.span,
                })
            }
            TokenKind::StringLit(v) => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::String(v)),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::Bool(true)),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::Bool(false)),
                    span: tok.span,
                })
            }
            TokenKind::Unknown => {
                let tok = self.bump();
                Some(Expr {
                    kind: ExprKind::Literal(Literal::Unknown),
                    span: tok.span,
                })
            }
            TokenKind::Schema => {
                let schema_span = self.bump().span;
                self.expect(&TokenKind::ColonColon)?;
                let table = self.expect_ident()?;
                let span = schema_span.merge(table.span);
                Some(Expr {
                    kind: ExprKind::Path(TypePath {
                        segments: vec![Spanned::new("schema".to_string(), schema_span), table],
                    }),
                    span,
                })
            }
            TokenKind::Mod => {
                let mod_span = self.bump().span;
                if self.eat(&TokenKind::ColonColon).is_none() {
                    let tok = self.peek().clone();
                    self.error(
                        tok.span,
                        format!(
                            "expected `::noop` after `mod` in expression position, found {}",
                            tok.kind.describe()
                        ),
                    );
                    return None;
                }
                match self.peek_kind().clone() {
                    TokenKind::Ident(ref name) if name == "noop" => {
                        let end = self.bump().span;
                        Some(Expr {
                            kind: ExprKind::ModNoop,
                            span: mod_span.merge(end),
                        })
                    }
                    TokenKind::Ident(other) => {
                        let tok = self.peek().clone();
                        self.error(
                            tok.span,
                            format!(
                                "expected `::noop` after `mod` in expression position, found `{other}`"
                            ),
                        );
                        None
                    }
                    _ => {
                        let tok = self.peek().clone();
                        self.error(
                            tok.span,
                            format!(
                                "expected `::noop` after `mod` in expression position, found {}",
                                tok.kind.describe()
                            ),
                        );
                        None
                    }
                }
            }
            TokenKind::Ident(_) => {
                let path = self.parse_type_path()?;
                let pspan = path.span();
                if !no_brace && self.eat(&TokenKind::LBrace).is_some() {
                    let mut fields = Vec::new();
                    while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                        let fname = self.expect_ident()?;
                        let (value, fend) = if self.eat(&TokenKind::Colon).is_some() {
                            let val = self.parse_expr(false)?;
                            let fend = val.span;
                            (Some(val), fend)
                        } else {
                            (None, fname.span)
                        };
                        let fspan = fname.span.merge(fend);
                        fields.push(StructLitField {
                            name: fname,
                            value,
                            span: fspan,
                        });
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RBrace)?.span;
                    Some(Expr {
                        kind: ExprKind::StructLit { path, fields },
                        span: pspan.merge(end),
                    })
                } else {
                    Some(Expr {
                        kind: ExprKind::Path(path),
                        span: pspan,
                    })
                }
            }
            TokenKind::LBracket => {
                let start = self.bump().span;
                let mut items = Vec::new();
                while !self.at(&TokenKind::RBracket) && !self.at_eof() {
                    items.push(self.parse_expr(false)?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RBracket)?.span;
                Some(Expr {
                    kind: ExprKind::ListLit(items),
                    span: start.merge(end),
                })
            }
            TokenKind::LParen => {
                let start = self.bump().span;
                if let Some(end) = self.eat(&TokenKind::RParen) {
                    return Some(Expr {
                        kind: ExprKind::Literal(Literal::Unit),
                        span: start.merge(end.span),
                    });
                }
                let first = self.parse_expr(false)?;
                if self.eat(&TokenKind::Colon).is_some() {
                    let ty = self.parse_type_expr()?;
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Expr {
                        kind: ExprKind::Ascribe {
                            expr: Box::new(first),
                            ty,
                        },
                        span: start.merge(end),
                    })
                } else if self.eat(&TokenKind::Comma).is_some() {
                    let mut items = vec![first];
                    while !self.at(&TokenKind::RParen) && !self.at_eof() {
                        items.push(self.parse_expr(false)?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Expr {
                        kind: ExprKind::TupleLit(items),
                        span: start.merge(end),
                    })
                } else {
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(Expr {
                        kind: first.kind,
                        span: start.merge(end),
                    })
                }
            }
            _ => {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!("expected expression, found {}", tok.kind.describe()),
                );
                None
            }
        }
    }

    // ---- Query Callbacks & Expressions ----

    fn parse_query_callback(&mut self) -> Option<QueryCallback> {
        let start = self.expect(&TokenKind::Backslash)?.span;
        let pattern = self.parse_irrefutable_pattern()?;
        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type_expr()?)
        } else {
            None
        };
        self.expect(&TokenKind::Arrow)?;
        let body = self.parse_qexpr(false)?;
        let span = start.merge(body.span);
        Some(QueryCallback {
            pattern,
            ty,
            body: Box::new(body),
            span,
        })
    }

    fn parse_qexpr(&mut self, no_brace: bool) -> Option<QExpr> {
        if self.at(&TokenKind::If) {
            self.parse_q_if()
        } else {
            self.parse_q_or(no_brace).map(|(expr, _)| expr)
        }
    }

    fn parse_q_if(&mut self) -> Option<QExpr> {
        let start = self.expect(&TokenKind::If)?.span;
        let cond = self.parse_qexpr(true)?;
        self.expect(&TokenKind::LBrace)?;
        let then_expr = self.parse_qexpr(false)?;
        self.expect(&TokenKind::RBrace)?;
        self.expect(&TokenKind::Else)?;
        let (else_expr, end) = if self.at(&TokenKind::If) {
            let e = self.parse_q_if()?;
            let end = e.span;
            (e, end)
        } else {
            self.expect(&TokenKind::LBrace)?;
            let e = self.parse_qexpr(false)?;
            let end = self.expect(&TokenKind::RBrace)?.span;
            (e, end)
        };
        Some(QExpr {
            kind: QExprKind::If {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            },
            span: start.merge(end),
        })
    }

    fn parse_q_or(&mut self, no_brace: bool) -> Option<(QExpr, bool)> {
        let (mut left, mut is_coal) = self.parse_q_and(no_brace)?;
        while let Some(op_tok) = self.eat(&TokenKind::OrOr) {
            let (right, r_coal) = self.parse_q_and(no_brace)?;
            if is_coal || r_coal {
                self.error(
                    op_tok.span,
                    "cannot mix `??` with `||` without parentheses; add parentheses to clarify precedence",
                );
            }
            let span = left.span.merge(right.span);
            left = QExpr {
                kind: QExprKind::Binary {
                    op: BinOp::Or,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
            is_coal = false;
        }
        Some((left, is_coal))
    }

    fn parse_q_and(&mut self, no_brace: bool) -> Option<(QExpr, bool)> {
        let (mut left, mut is_coal) = self.parse_q_cmp(no_brace)?;
        while let Some(op_tok) = self.eat(&TokenKind::AndAnd) {
            let (right, r_coal) = self.parse_q_cmp(no_brace)?;
            if is_coal || r_coal {
                self.error(
                    op_tok.span,
                    "cannot mix `??` with `&&` without parentheses; add parentheses to clarify precedence",
                );
            }
            let span = left.span.merge(right.span);
            left = QExpr {
                kind: QExprKind::Binary {
                    op: BinOp::And,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
            is_coal = false;
        }
        Some((left, is_coal))
    }

    fn parse_q_cmp(&mut self, no_brace: bool) -> Option<(QExpr, bool)> {
        let (left, l_coal) = self.parse_q_coalesce(no_brace)?;
        if let Some(in_tok) = self.eat(&TokenKind::In) {
            if l_coal {
                self.error(
                    in_tok.span,
                    "cannot mix `??` with `in` without parentheses; add parentheses to clarify precedence",
                );
            }
            let (rhs, end) = if self.eat(&TokenKind::LBracket).is_some() {
                let mut items = Vec::new();
                while !self.at(&TokenKind::RBracket) && !self.at_eof() {
                    items.push(self.parse_qexpr(false)?);
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let end = self.expect(&TokenKind::RBracket)?.span;
                (QInRhs::List(items), end)
            } else {
                let mut deref_count = 0usize;
                while self.eat(&TokenKind::Star).is_some() {
                    deref_count += 1;
                }
                let base = self.expect_ident()?;
                let mut end = base.span;
                let mut steps = Vec::new();
                while self.eat(&TokenKind::Dot).is_some() {
                    match self.peek_kind().clone() {
                        TokenKind::Ident(name) => {
                            let tok = self.bump();
                            end = tok.span;
                            steps.push(QPathStep::Field(Spanned::new(name, tok.span)));
                        }
                        TokenKind::IntLit(idx) if idx >= 0 => {
                            let tok = self.bump();
                            end = tok.span;
                            steps.push(QPathStep::TupleIndex(idx as usize, tok.span));
                        }
                        _ => {
                            let tok = self.peek().clone();
                            self.error(tok.span, "expected field name or tuple index after `.`");
                            return None;
                        }
                    }
                }
                for _ in 0..deref_count {
                    steps.push(QPathStep::Deref);
                }
                (QInRhs::Path { base, steps }, end)
            };
            let span = left.span.merge(end);
            let expr = QExpr {
                kind: QExprKind::In {
                    expr: Box::new(left),
                    rhs,
                },
                span,
            };
            // `in` in query expressions parses a restricted RHS, so catch trailing `??` here too.
            if let Some(qq_tok) = self.eat(&TokenKind::QuestionQuestion) {
                if !l_coal {
                    self.error(
                        qq_tok.span,
                        "cannot mix `??` with `in` without parentheses; add parentheses to clarify precedence",
                    );
                }
                let _ = self.parse_q_coalesce(no_brace);
            }
            Some((expr, false))
        } else if let Some(op) = self.peek_cmp_op().filter(|op| *op != BinOp::In) {
            let op_tok = self.bump();
            let (right, r_coal) = self.parse_q_coalesce(no_brace)?;
            if l_coal || r_coal {
                self.error(
                    op_tok.span,
                    format!(
                        "cannot mix `??` with `{op}` without parentheses; add parentheses to clarify precedence"
                    ),
                );
            }
            let span = left.span.merge(right.span);
            Some((
                QExpr {
                    kind: QExprKind::Binary {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    span,
                },
                false,
            ))
        } else {
            Some((left, l_coal))
        }
    }

    fn parse_q_coalesce(&mut self, no_brace: bool) -> Option<(QExpr, bool)> {
        let left = self.parse_q_add(no_brace)?;
        if self.eat(&TokenKind::QuestionQuestion).is_some() {
            let (right, _) = self.parse_q_coalesce(no_brace)?;
            let span = left.span.merge(right.span);
            Some((
                QExpr {
                    kind: QExprKind::Binary {
                        op: BinOp::Coalesce,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    span,
                },
                true,
            ))
        } else {
            Some((left, false))
        }
    }

    fn parse_q_add(&mut self, no_brace: bool) -> Option<QExpr> {
        let mut left = self.parse_q_mul(no_brace)?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let right = self.parse_q_mul(no_brace)?;
            let span = left.span.merge(right.span);
            left = QExpr {
                kind: QExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        Some(left)
    }

    fn parse_q_mul(&mut self, no_brace: bool) -> Option<QExpr> {
        let mut left = self.parse_q_unary(no_brace)?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let right = self.parse_q_unary(no_brace)?;
            let span = left.span.merge(right.span);
            left = QExpr {
                kind: QExprKind::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        Some(left)
    }

    fn parse_q_unary(&mut self, no_brace: bool) -> Option<QExpr> {
        match self.peek_kind() {
            TokenKind::Bang => {
                let start = self.bump().span;
                let expr = self.parse_q_unary(no_brace)?;
                let span = start.merge(expr.span);
                Some(QExpr {
                    kind: QExprKind::Unary {
                        op: UnOp::Not,
                        expr: Box::new(expr),
                    },
                    span,
                })
            }
            TokenKind::Minus => {
                let start = self.bump().span;
                let expr = self.parse_q_unary(no_brace)?;
                let span = start.merge(expr.span);
                Some(QExpr {
                    kind: QExprKind::Unary {
                        op: UnOp::Neg,
                        expr: Box::new(expr),
                    },
                    span,
                })
            }
            TokenKind::Star => {
                let start = self.bump().span;
                let expr = self.parse_q_unary(no_brace)?;
                let span = start.merge(expr.span);
                Some(QExpr {
                    kind: QExprKind::Deref(Box::new(expr)),
                    span,
                })
            }
            _ => self.parse_q_postfix(no_brace),
        }
    }

    fn parse_q_postfix(&mut self, no_brace: bool) -> Option<QExpr> {
        let mut expr = self.parse_q_primary()?;
        loop {
            if let Some(dot_tok) = self.eat(&TokenKind::Dot) {
                match self.peek_kind().clone() {
                    TokenKind::Ident(name) => {
                        let tok = self.bump();
                        let ident = Spanned::new(name, tok.span);
                        let span = expr.span.merge(ident.span);
                        expr = QExpr {
                            kind: QExprKind::FieldAccess {
                                base: Box::new(expr),
                                field: ident,
                            },
                            span,
                        };
                    }
                    TokenKind::IntLit(idx) if idx >= 0 => {
                        let tok = self.bump();
                        let span = expr.span.merge(tok.span);
                        expr = QExpr {
                            kind: QExprKind::TupleAccess {
                                base: Box::new(expr),
                                index: idx as usize,
                                index_span: tok.span,
                            },
                            span,
                        };
                    }
                    _ => {
                        let tok = self.peek().clone();
                        self.error(tok.span, "expected field name or tuple index after `.`");
                        let cursor = Span::new(dot_tok.span.end, dot_tok.span.end);
                        expr = QExpr {
                            span: expr.span.merge(dot_tok.span),
                            kind: QExprKind::FieldAccess {
                                base: Box::new(expr),
                                field: Spanned::new(String::new(), cursor),
                            },
                        };
                        break;
                    }
                }
            } else if !no_brace && self.at(&TokenKind::LBrace) {
                let (clauses, end) = self.parse_record_update()?;
                let span = expr.span.merge(end);
                expr = QExpr {
                    kind: QExprKind::RecordUpdate {
                        base: Box::new(expr),
                        clauses,
                    },
                    span,
                };
            } else {
                break;
            }
        }
        Some(expr)
    }

    fn parse_q_primary(&mut self) -> Option<QExpr> {
        match self.peek_kind().clone() {
            TokenKind::IntLit(v) => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::Int(v)),
                    span: tok.span,
                })
            }
            TokenKind::FloatLit(v) => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::Float(v)),
                    span: tok.span,
                })
            }
            TokenKind::StringLit(v) => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::String(v)),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::Bool(true)),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::Bool(false)),
                    span: tok.span,
                })
            }
            TokenKind::Unknown => {
                let tok = self.bump();
                Some(QExpr {
                    kind: QExprKind::Literal(Literal::Unknown),
                    span: tok.span,
                })
            }
            TokenKind::Ident(name) => {
                let tok = self.bump();
                let ident = Spanned::new(name, tok.span);
                if self.eat(&TokenKind::LParen).is_some() {
                    let mut args = Vec::new();
                    while !self.at(&TokenKind::RParen) && !self.at_eof() {
                        args.push(self.parse_qexpr(false)?);
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let end = self.expect(&TokenKind::RParen)?.span;
                    let span = ident.span.merge(end);
                    Some(QExpr {
                        kind: QExprKind::Call { name: ident, args },
                        span,
                    })
                } else {
                    let span = ident.span;
                    Some(QExpr {
                        kind: QExprKind::Ident(ident),
                        span,
                    })
                }
            }
            TokenKind::LBrace => {
                let (items, span) = self.parse_record_lit_items()?;
                Some(QExpr {
                    kind: QExprKind::RecordLit(items),
                    span,
                })
            }
            TokenKind::LParen => {
                let start = self.bump().span;
                let inner = self.parse_qexpr(false)?;
                if self.eat(&TokenKind::Colon).is_some() {
                    let ty = self.parse_type_expr()?;
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(QExpr {
                        kind: QExprKind::Ascribe {
                            expr: Box::new(inner),
                            ty,
                        },
                        span: start.merge(end),
                    })
                } else {
                    let end = self.expect(&TokenKind::RParen)?.span;
                    Some(QExpr {
                        kind: inner.kind,
                        span: start.merge(end),
                    })
                }
            }
            _ => {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!("expected query expression, found {}", tok.kind.describe()),
                );
                None
            }
        }
    }

    fn parse_record_update(&mut self) -> Option<(Vec<RecordUpdateClause>, Span)> {
        self.expect(&TokenKind::LBrace)?;
        let mut clauses = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            if self.eat(&TokenKind::Minus).is_some() {
                let name = self.expect_ident()?;
                clauses.push(RecordUpdateClause::Remove(name));
            } else {
                let first = self.expect_ident()?;
                if self.eat(&TokenKind::FatArrow).is_some() {
                    let to = self.expect_ident()?;
                    clauses.push(RecordUpdateClause::Rename { from: first, to });
                } else if self.eat(&TokenKind::Dot).is_some() {
                    let field = self.expect_ident()?;
                    clauses.push(RecordUpdateClause::Shorthand { base: first, field });
                } else {
                    self.expect(&TokenKind::Colon)?;
                    let value = self.parse_qexpr(false)?;
                    clauses.push(RecordUpdateClause::Assign { name: first, value });
                }
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some((clauses, end))
    }

    fn parse_suite(&mut self, doc: Option<String>) -> Option<SuiteDecl> {
        let start = self.expect(&TokenKind::Suite)?.span;
        let name = self.expect_ident()?;
        self.expect(&TokenKind::LBrace)?;
        let mut items = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            self.reject_stray_doc_comments();
            if self.at(&TokenKind::RBrace) {
                break;
            }
            match self.peek_kind().clone() {
                TokenKind::Import => {
                    let istart = self.bump().span;
                    let path = self.parse_type_path()?;
                    let alias = if matches!(self.peek_kind(), TokenKind::Ident(s) if s == "as") {
                        self.bump();
                        Some(self.expect_ident()?)
                    } else {
                        None
                    };
                    let iend = self.expect(&TokenKind::Semi)?.span;
                    items.push(SuiteItem::ImportDb {
                        path,
                        alias,
                        span: istart.merge(iend),
                    });
                }
                TokenKind::Ident(s) if s == "db" => {
                    let dstart = self.bump().span;
                    let dname = self.expect_ident()?;
                    let parent =
                        if matches!(self.peek_kind(), TokenKind::Ident(p) if p == "from") {
                            self.bump();
                            Some(self.parse_type_path()?)
                        } else {
                            None
                        };
                    self.expect(&TokenKind::LBrace)?;
                    let mut tables = Vec::new();
                    while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                        tables.push(self.parse_seed_table_block()?);
                        self.eat(&TokenKind::Comma);
                    }
                    let dend = self.expect(&TokenKind::RBrace)?.span;
                    items.push(SuiteItem::Db(TestDbDecl {
                        name: dname,
                        parent,
                        tables,
                        span: dstart.merge(dend),
                    }));
                }
                TokenKind::Ident(s) if s == "test" => {
                    let tstart = self.bump().span;
                    let tname = self.expect_ident()?;
                    let params = self.parse_param_list()?;
                    let using_db =
                        if matches!(self.peek_kind(), TokenKind::Ident(u) if u == "using") {
                            self.bump();
                            Some(self.parse_type_path()?)
                        } else {
                            None
                        };
                    let body = self.parse_block()?;
                    let mut tend = body.span;
                    let cases =
                        if matches!(self.peek_kind(), TokenKind::Ident(p) if p == "params") {
                            let pstart = self.bump().span;
                            self.expect(&TokenKind::LBrace)?;
                            let mut case_list = Vec::new();
                            while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                                let tok = self.peek().clone();
                                let label = match tok.kind {
                                    TokenKind::StringLit(val) => {
                                        self.bump();
                                        Spanned::new(val, tok.span)
                                    }
                                    _ => {
                                        self.error(
                                            tok.span,
                                            format!(
                                                "expected string case label in `params`, found {}",
                                                tok.kind.describe()
                                            ),
                                        );
                                        return None;
                                    }
                                };
                                self.expect(&TokenKind::Colon)?;
                                let value = self.parse_expr(false)?;
                                let cspan = label.span.merge(value.span);
                                case_list.push(TestParamCase {
                                    label,
                                    value,
                                    span: cspan,
                                });
                                if self.eat(&TokenKind::Comma).is_none() {
                                    break;
                                }
                            }
                            let pend = self.expect(&TokenKind::RBrace)?.span;
                            tend = pend;
                            Some(Spanned::new(case_list, pstart.merge(pend)))
                        } else {
                            None
                        };
                    items.push(SuiteItem::Test(TestDecl {
                        name: tname,
                        params,
                        using_db,
                        body,
                        cases,
                        span: tstart.merge(tend),
                    }));
                }
                _ => {
                    let tok = self.bump();
                    self.error(
                        tok.span,
                        format!(
                            "expected `import`, `db`, or `test` inside `suite`, found {}",
                            tok.kind.describe()
                        ),
                    );
                    return None;
                }
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some(SuiteDecl {
            doc,
            name,
            items,
            span: start.merge(end),
        })
    }

    fn parse_seed_table_block(&mut self) -> Option<SeedTableBlock> {
        let table = self.expect_ident()?;
        self.expect(&TokenKind::LBrace)?;
        let mut rows = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let (fields, rspan) = self.parse_record_lit_expr()?;
            rows.push(Spanned::new(fields, rspan));
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        let span = table.span.merge(end);
        Some(SeedTableBlock { table, rows, span })
    }

    fn parse_record_lit_items(&mut self) -> Option<(Vec<RecordLitItem>, Span)> {
        let start = self.expect(&TokenKind::LBrace)?.span;
        let mut items = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let first = self.expect_ident()?;
            if self.eat(&TokenKind::Dot).is_some() {
                let field = self.expect_ident()?;
                items.push(RecordLitItem::Shorthand { base: first, field });
            } else if self.eat(&TokenKind::Colon).is_some() {
                let value = self.parse_qexpr(false)?;
                items.push(RecordLitItem::Assign { name: first, value });
            } else if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RBrace) {
                items.push(RecordLitItem::BareShorthand(first));
            } else {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!(
                        "expected `:`, `.`, `,`, or `}}` in record literal, found {}",
                        tok.kind.describe()
                    ),
                );
                return None;
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some((items, start.merge(end)))
    }

    fn parse_record_lit_expr(&mut self) -> Option<(Vec<StructLitField>, Span)> {
        let start = self.expect(&TokenKind::LBrace)?.span;
        let mut fields = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let fname = self.expect_ident()?;
            let (value, fend) = if self.eat(&TokenKind::Colon).is_some() {
                let val = self.parse_expr(false)?;
                let fend = val.span;
                (Some(val), fend)
            } else if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RBrace) {
                (None, fname.span)
            } else {
                let tok = self.peek().clone();
                self.error(
                    tok.span,
                    format!(
                        "expected `:`, `,`, or `}}` in record literal, found {}",
                        tok.kind.describe()
                    ),
                );
                return None;
            };
            let fspan = fname.span.merge(fend);
            fields.push(StructLitField {
                name: fname,
                value,
                span: fspan,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = self.expect(&TokenKind::RBrace)?.span;
        Some((fields, start.merge(end)))
    }

    fn parse_sort_keys_inner(&mut self) -> Option<Vec<SortKey>> {
        let mut keys = Vec::new();
        if self.at(&TokenKind::RParen) {
            let tok = self.peek().clone();
            self.error(tok.span, "`sort` requires at least one sort key");
        }
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let field = self.expect_field_selector()?;
            let mut end = field.span;
            let dir = match self.peek_kind() {
                TokenKind::Ident(s) if s == "asc" => {
                    end = self.bump().span;
                    SortDir::Asc
                }
                TokenKind::Ident(s) if s == "desc" => {
                    end = self.bump().span;
                    SortDir::Desc
                }
                _ => SortDir::Asc,
            };
            let unknowns = match self.peek_kind() {
                TokenKind::Ident(s) if s == "unknowns_first" => {
                    end = self.bump().span;
                    UnknownsOrder::First
                }
                TokenKind::Ident(s) if s == "unknowns_last" => {
                    end = self.bump().span;
                    UnknownsOrder::Last
                }
                _ => UnknownsOrder::default_for(dir),
            };
            let span = field.span.merge(end);
            keys.push(SortKey {
                field,
                dir,
                unknowns,
                span,
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        Some(keys)
    }

    fn parse_window_frame(
        &mut self,
        mode: rpcql_core::WindowFrameMode,
    ) -> Option<rpcql_core::WindowFrame> {
        let start = if self.eat(&TokenKind::DotDotEq).is_some() {
            rpcql_core::WindowFrameBound::UnboundedPreceding
        } else {
            let bound = self.parse_window_bound()?;
            self.expect(&TokenKind::DotDotEq)?;
            bound
        };
        let end = if self.at(&TokenKind::RParen) {
            rpcql_core::WindowFrameBound::UnboundedFollowing
        } else {
            self.parse_window_bound()?
        };
        Some(rpcql_core::WindowFrame { mode, start, end })
    }

    fn parse_window_bound(&mut self) -> Option<rpcql_core::WindowFrameBound> {
        self.expect(&TokenKind::At)?;
        if self.eat(&TokenKind::Minus).is_some() {
            let n = self.expect_nonneg_int()?;
            Some(if n == 0 {
                rpcql_core::WindowFrameBound::CurrentRow
            } else {
                rpcql_core::WindowFrameBound::Preceding(n)
            })
        } else if self.eat(&TokenKind::Plus).is_some() {
            let n = self.expect_nonneg_int()?;
            Some(if n == 0 {
                rpcql_core::WindowFrameBound::CurrentRow
            } else {
                rpcql_core::WindowFrameBound::Following(n)
            })
        } else {
            Some(rpcql_core::WindowFrameBound::CurrentRow)
        }
    }

    fn expect_nonneg_int(&mut self) -> Option<u64> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::IntLit(n) if n >= 0 => {
                self.bump();
                Some(n as u64)
            }
            _ => {
                self.error(
                    tok.span,
                    format!(
                        "expected non-negative integer offset, found {}",
                        tok.kind.describe()
                    ),
                );
                None
            }
        }
    }
}

fn expr_to_lvalue(expr: &Expr) -> Option<LValue> {
    match &expr.kind {
        ExprKind::Path(path) if path.is_single() => Some(LValue::Local(path.first().clone())),
        ExprKind::Deref(inner) => Some(LValue::Deref(Box::new(expr_to_lvalue(inner)?))),
        ExprKind::FieldAccess { base, field } if !field.node.is_empty() => Some(LValue::Field {
            base: Box::new(expr_to_lvalue(base)?),
            field: field.clone(),
        }),
        _ => None,
    }
}

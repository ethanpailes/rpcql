use crate::state::{DocRef, Document, WorldState};
use crate::util::{
    BUILTINS, KEYWORDS, MOD_OPS, REL_OPS, builtin_info, is_valid_ident, path_to_uri, pos_to_offset,
    ranges_overlap, rel_op_info, span_to_range,
};
use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionResponse, DocumentHighlight,
    DocumentHighlightKind, DocumentSymbol, DocumentSymbolResponse, FoldingRange, FoldingRangeKind,
    GotoDefinitionResponse, Hover, HoverContents, InlayHint, InlayHintKind, InlayHintLabel,
    Location, MarkupContent, MarkupKind, ParameterInformation, ParameterLabel, Position,
    PrepareRenameResponse, Range, SemanticToken, SemanticTokenModifier, SemanticTokenType,
    SemanticTokens, SemanticTokensLegend, SemanticTokensResult, SignatureHelp,
    SignatureInformation, SymbolKind as LspSymbolKind, TextEdit, WorkspaceEdit,
};
use rpcql_compiler::ast::{
    self, Block, Expr, ExprKind, Item, Pattern, PatternKind, QueryCallback, RelOpCall, Stmt,
};
use rpcql_compiler::infer::InfType;
use rpcql_compiler::semantics::{SemanticIndex, Symbol, SymbolKind};
use rpcql_compiler::token::{Token, TokenKind};
use rpcql_core::{Capabilities, LineIndex, Span, StructId, find_ddl_symbol_span};
use std::collections::{BTreeSet, HashMap};

const TT_KEYWORD: u32 = 0;
const TT_TYPE: u32 = 1;
const TT_STRUCT: u32 = 2;
const TT_ENUM: u32 = 3;
const TT_ENUM_MEMBER: u32 = 4;
const TT_TYPE_PARAM: u32 = 5;
const TT_FUNCTION: u32 = 6;
const TT_METHOD: u32 = 7;
const TT_VARIABLE: u32 = 8;
const TT_PARAMETER: u32 = 9;
const TT_PROPERTY: u32 = 10;
const TT_NAMESPACE: u32 = 11;
const TT_MACRO: u32 = 12;
const TT_STRING: u32 = 13;
const TT_NUMBER: u32 = 14;
const TT_COMMENT: u32 = 15;
const TT_OPERATOR: u32 = 16;

const TM_DECLARATION: u32 = 1 << 0;
const TM_DOCUMENTATION: u32 = 1 << 1;

pub fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::KEYWORD,
            SemanticTokenType::TYPE,
            SemanticTokenType::STRUCT,
            SemanticTokenType::ENUM,
            SemanticTokenType::ENUM_MEMBER,
            SemanticTokenType::TYPE_PARAMETER,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::METHOD,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::MACRO,
            SemanticTokenType::STRING,
            SemanticTokenType::NUMBER,
            SemanticTokenType::COMMENT,
            SemanticTokenType::OPERATOR,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::DOCUMENTATION,
        ],
    }
}

pub fn semantic_tokens_full(doc: &Document) -> SemanticTokensResult {
    let mut raw: Vec<(u32, u32, u32, u32, u32)> = Vec::new();
    let def_spans: BTreeSet<(usize, usize)> = doc
        .analysis
        .semantics
        .definitions
        .iter()
        .map(|(s, _)| (s.start, s.end))
        .collect();
    let contextual_kw_spans = collect_suite_keyword_spans(&doc.analysis.tokens);

    for tok in &doc.analysis.tokens {
        let Some((tt, mods)) =
            classify_token(doc, &tok.kind, tok.span, &def_spans, &contextual_kw_spans)
        else {
            continue;
        };
        push_multiline_token(&doc.line_index, &doc.text, tok.span, tt, mods, &mut raw);
    }

    for comment in &doc.analysis.comments {
        push_multiline_token(
            &doc.line_index,
            &doc.text,
            comment.span,
            TT_COMMENT,
            0,
            &mut raw,
        );
    }

    raw.sort_by_key(|t| (t.0, t.1));

    let mut data = Vec::with_capacity(raw.len());
    let mut prev_line = 0u32;
    let mut prev_start = 0u32;
    for (line, start, length, token_type, token_modifiers_bitset) in raw {
        if length == 0 {
            continue;
        }
        let delta_line = line - prev_line;
        let delta_start = if delta_line == 0 {
            start.saturating_sub(prev_start)
        } else {
            start
        };
        data.push(SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type,
            token_modifiers_bitset,
        });
        prev_line = line;
        prev_start = start;
    }

    SemanticTokensResult::Tokens(SemanticTokens {
        result_id: None,
        data,
    })
}

fn collect_suite_keyword_spans(tokens: &[Token]) -> BTreeSet<(usize, usize)> {
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum State {
        Outside,
        SuiteHeader,
        Body,
        SkipSemi,
        DbName,
        DbAfterName,
        DbParent,
        TestName,
        TestAfterName,
        TestParams,
        TestAfterParams,
        TestUsingDb,
        InsideBlock,
        InsideTestBody,
        AfterTestBody,
        ParamsWaitBrace,
    }

    let toks: Vec<&Token> = tokens
        .iter()
        .filter(|tok| !matches!(tok.kind, TokenKind::DocComment(_)))
        .collect();
    let mut out = BTreeSet::new();
    let mut state = State::Outside;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut param_brace_depth = 0usize;
    let mut i = 0usize;

    while i < toks.len() {
        let tok = toks[i];
        match state {
            State::Outside => {
                if matches!(tok.kind, TokenKind::Suite) {
                    state = State::SuiteHeader;
                }
            }
            State::SuiteHeader => match tok.kind {
                TokenKind::LBrace => {
                    brace_depth = 1;
                    state = State::Body;
                }
                TokenKind::Semi => state = State::Outside,
                _ => {}
            },
            State::Body => match &tok.kind {
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                TokenKind::Import => state = State::SkipSemi,
                TokenKind::Ident(name) if name == "db" => {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::DbName;
                }
                TokenKind::Ident(name) if name == "test" => {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::TestName;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideBlock;
                }
                _ => {}
            },
            State::SkipSemi => match tok.kind {
                TokenKind::Semi => state = State::Body,
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::DbName => match tok.kind {
                TokenKind::Ident(_) => state = State::DbAfterName,
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideBlock;
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::DbAfterName => match &tok.kind {
                TokenKind::Ident(name) if name == "from" => {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::DbParent;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideBlock;
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::DbParent | State::TestUsingDb | State::ParamsWaitBrace => match tok.kind {
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = if state == State::TestUsingDb {
                        State::InsideTestBody
                    } else {
                        State::InsideBlock
                    };
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::TestName => match tok.kind {
                TokenKind::Ident(_) => state = State::TestAfterName,
                TokenKind::LParen => {
                    paren_depth = 1;
                    param_brace_depth = 0;
                    state = State::TestParams;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideTestBody;
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::TestAfterName => match &tok.kind {
                TokenKind::LParen => {
                    paren_depth = 1;
                    param_brace_depth = 0;
                    state = State::TestParams;
                }
                TokenKind::Ident(name) if name == "using" => {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::TestUsingDb;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideTestBody;
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::TestParams => match tok.kind {
                TokenKind::LParen => paren_depth += 1,
                TokenKind::RParen => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        param_brace_depth = 0;
                        state = State::TestAfterParams;
                    }
                }
                TokenKind::LBrace => {
                    let prev_starts_type = i
                        .checked_sub(1)
                        .and_then(|prev| toks.get(prev))
                        .is_some_and(|t| {
                            matches!(
                                t.kind,
                                TokenKind::Colon
                                    | TokenKind::Lt
                                    | TokenKind::Comma
                                    | TokenKind::LParen
                                    | TokenKind::Rel
                                    | TokenKind::Mod
                                    | TokenKind::Star
                                    | TokenKind::Arrow
                                    | TokenKind::LBracket
                            )
                        });
                    if param_brace_depth > 0 || prev_starts_type {
                        param_brace_depth += 1;
                    } else {
                        paren_depth = 0;
                        brace_depth += 1;
                        state = State::InsideTestBody;
                    }
                }
                TokenKind::RBrace => {
                    if param_brace_depth > 0 {
                        param_brace_depth -= 1;
                    } else {
                        paren_depth = 0;
                        brace_depth = 0;
                        state = State::Outside;
                    }
                }
                TokenKind::Semi if param_brace_depth > 0 => {
                    brace_depth += param_brace_depth;
                    param_brace_depth = 0;
                    paren_depth = 0;
                    state = State::InsideTestBody;
                }
                TokenKind::Suite => {
                    paren_depth = 0;
                    param_brace_depth = 0;
                    brace_depth = 0;
                    state = State::SuiteHeader;
                }
                _ => {}
            },
            State::TestAfterParams => match &tok.kind {
                TokenKind::Ident(name) if name == "using" => {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::TestUsingDb;
                }
                TokenKind::LBrace => {
                    brace_depth += 1;
                    state = State::InsideTestBody;
                }
                TokenKind::RBrace => {
                    brace_depth = 0;
                    state = State::Outside;
                }
                _ => {}
            },
            State::InsideBlock => match tok.kind {
                TokenKind::LBrace => brace_depth += 1,
                TokenKind::RBrace => {
                    brace_depth -= 1;
                    if brace_depth == 1 {
                        state = State::Body;
                    } else if brace_depth == 0 {
                        state = State::Outside;
                    }
                }
                _ => {}
            },
            State::InsideTestBody => match &tok.kind {
                TokenKind::LBrace => brace_depth += 1,
                TokenKind::RBrace => {
                    brace_depth -= 1;
                    if brace_depth == 1 {
                        state = State::AfterTestBody;
                    } else if brace_depth == 0 {
                        state = State::Outside;
                    }
                }
                TokenKind::Ident(name)
                    if name == "seed"
                        && matches!(toks.get(i + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
                        && matches!(toks.get(i + 2).map(|t| &t.kind), Some(TokenKind::LBrace))
                        && !matches!(
                            i.checked_sub(1).and_then(|prev| toks.get(prev)).map(|t| &t.kind),
                            Some(TokenKind::Dot | TokenKind::Colon | TokenKind::ColonColon)
                        ) =>
                {
                    out.insert((tok.span.start, tok.span.end));
                }
                _ => {}
            },
            State::AfterTestBody => {
                if matches!(&tok.kind, TokenKind::Ident(name) if name == "params") {
                    out.insert((tok.span.start, tok.span.end));
                    state = State::ParamsWaitBrace;
                } else {
                    state = State::Body;
                    continue;
                }
            }
        }
        i += 1;
    }

    out
}

fn classify_token(
    doc: &Document,
    kind: &TokenKind,
    span: Span,
    def_spans: &BTreeSet<(usize, usize)>,
    contextual_kw_spans: &BTreeSet<(usize, usize)>,
) -> Option<(u32, u32)> {
    match kind {
        TokenKind::Eof => None,
        TokenKind::DocComment(_) => Some((TT_COMMENT, TM_DOCUMENTATION)),
        TokenKind::StringLit(_) => Some((TT_STRING, 0)),
        TokenKind::IntLit(_) | TokenKind::FloatLit(_) => Some((TT_NUMBER, 0)),
        TokenKind::Break
        | TokenKind::Continue
        | TokenKind::Else
        | TokenKind::Enum
        | TokenKind::False
        | TokenKind::Fn
        | TokenKind::For
        | TokenKind::If
        | TokenKind::Import
        | TokenKind::In
        | TokenKind::Let
        | TokenKind::Match
        | TokenKind::Mod
        | TokenKind::Modify
        | TokenKind::Query
        | TokenKind::Rel
        | TokenKind::Return
        | TokenKind::Schema
        | TokenKind::Struct
        | TokenKind::Suite
        | TokenKind::True
        | TokenKind::Type
        | TokenKind::Typeof
        | TokenKind::Unknown
        | TokenKind::Var
        | TokenKind::While => Some((TT_KEYWORD, 0)),
        TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Percent
        | TokenKind::Bang
        | TokenKind::Amp
        | TokenKind::AndAnd
        | TokenKind::OrOr
        | TokenKind::QuestionQuestion
        | TokenKind::EqEq
        | TokenKind::BangEq
        | TokenKind::Lt
        | TokenKind::LtEq
        | TokenKind::Gt
        | TokenKind::GtEq
        | TokenKind::Eq
        | TokenKind::Arrow
        | TokenKind::FatArrow
        | TokenKind::Pipe => Some((TT_OPERATOR, 0)),
        TokenKind::Ident(name) => {
            if contextual_kw_spans.contains(&(span.start, span.end)) {
                return Some((TT_KEYWORD, 0));
            }
            if matches!(name.as_str(), "Maybe" | "List" | "First" | "One") {
                return Some((TT_TYPE, 0));
            }
            let is_def = def_spans.contains(&(span.start, span.end));
            let mods = if is_def { TM_DECLARATION } else { 0 };
            if let Some((_, sym)) = doc.analysis.semantics.symbol_at(span.start) {
                let tt = match sym.kind {
                    SymbolKind::Local => TT_VARIABLE,
                    SymbolKind::RowParam => TT_PARAMETER,
                    SymbolKind::Table => TT_NAMESPACE,
                    SymbolKind::Column | SymbolKind::StructField => TT_PROPERTY,
                    SymbolKind::Function
                    | SymbolKind::Query
                    | SymbolKind::Modify
                    | SymbolKind::DialectFn => TT_FUNCTION,
                    SymbolKind::RelOp => TT_METHOD,
                    SymbolKind::Struct => TT_STRUCT,
                    SymbolKind::Enum => TT_ENUM,
                    SymbolKind::EnumVariant => TT_ENUM_MEMBER,
                    SymbolKind::TypeAlias | SymbolKind::ScalarType => TT_TYPE,
                    SymbolKind::TypeParam => TT_TYPE_PARAM,
                    SymbolKind::Builtin => TT_MACRO,
                    SymbolKind::Module => TT_NAMESPACE,
                };
                return Some((tt, mods));
            }
            None
        }
        _ => None,
    }
}

fn push_multiline_token(
    index: &LineIndex,
    source: &str,
    span: Span,
    token_type: u32,
    mods: u32,
    out: &mut Vec<(u32, u32, u32, u32, u32)>,
) {
    let start = source.floor_char_boundary(span.start.min(source.len()));
    let end = source.floor_char_boundary(span.end.min(source.len()));
    if start >= end {
        return;
    }
    let slice = &source[start..end];
    let mut cur_byte = start;
    for segment in slice.split('\n') {
        let trimmed = segment.strip_suffix('\r').unwrap_or(segment);
        let len_utf16: u32 = trimmed.chars().map(char::len_utf16 as fn(char) -> usize).sum::<usize>() as u32;
        if len_utf16 > 0 {
            let (line, col) = index.line_col_utf16(source, cur_byte);
            out.push((line, col, len_utf16, token_type, mods));
        }
        cur_byte += segment.len() + 1;
    }
}

fn lookup_symbol_at_pos(doc: &Document, pos: Position) -> Option<(Span, &Symbol)> {
    let offset = pos_to_offset(&doc.line_index, &doc.text, pos);
    doc.analysis
        .semantics
        .symbol_at(offset)
        .or_else(|| offset.checked_sub(1).and_then(|o| doc.analysis.semantics.symbol_at(o)))
}

pub fn hover(doc: &Document, pos: Position) -> Option<Hover> {
    let offset = pos_to_offset(&doc.line_index, &doc.text, pos);
    let sym_hit = lookup_symbol_at_pos(doc, pos);
    let ty_hit = doc
        .analysis
        .semantics
        .type_at(offset)
        .or_else(|| offset.checked_sub(1).and_then(|o| doc.analysis.semantics.type_at(o)));

    let (span, mut md) = if let Some((span, sym)) = sym_hit {
        let header = format_symbol_hover_header(doc, sym, ty_hit.map(|(_, t)| t));
        let mut content = format!("```rpcql\n{header}\n```");
        if let Some(d) = &sym.doc {
            content.push_str("\n\n");
            content.push_str(d);
        } else if sym.kind == SymbolKind::RelOp {
            if let Some((_, d)) = rel_op_info(&sym.name) {
                content.push_str("\n\n");
                content.push_str(d);
            }
        } else if sym.kind == SymbolKind::Builtin {
            if let Some((_, d)) = builtin_info(&sym.name) {
                content.push_str("\n\n");
                content.push_str(d);
            }
        }
        (span, content)
    } else if let Some((span, ty)) = ty_hit {
        if matches!(ty, InfType::Error) {
            return None;
        }
        (span, format!("```rpcql\n{ty}\n```"))
    } else {
        return None;
    };

    if md.is_empty() {
        md.push_str("`unknown`");
    }
    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: md,
        }),
        range: Some(span_to_range(&doc.line_index, &doc.text, span)),
    })
}

fn format_symbol_hover_header(doc: &Document, sym: &Symbol, ty: Option<&InfType>) -> String {
    match sym.kind {
        SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify => {
            if let Some(sig) = lookup_callable_signature(doc, sym) {
                return sig;
            }
            let kw = match sym.kind {
                SymbolKind::Function => "fn",
                SymbolKind::Query => "query",
                _ => "modify",
            };
            format!("{kw} {}", sym.name)
        }
        SymbolKind::Table => {
            if let Some(ts) = doc.catalog.get(&sym.name) {
                let mut lines = vec![format!("table {} {{", ts.name)];
                for (col, cty) in &ts.columns {
                    let mut flags = String::new();
                    if ts.has_default(col) {
                        flags.push_str(" /* DEFAULT */");
                    }
                    if ts.is_generated(col) {
                        flags.push_str(" /* GENERATED */");
                    }
                    lines.push(format!("    {col}: {cty},{flags}"));
                }
                lines.push("}".to_string());
                lines.join("\n")
            } else {
                format!("table {}", sym.name)
            }
        }
        SymbolKind::DialectFn => {
            if let Some(sig) = doc.dialect.as_dialect().scalar_fn_sig(&sym.name) {
                let params: Vec<String> = sig.params.iter().map(|t| t.to_string()).collect();
                format!(
                    "// dialect: {}\nfn {}({}) -> {}",
                    doc.dialect.as_dialect().name(),
                    sym.name,
                    params.join(", "),
                    sig.ret
                )
            } else {
                format!("fn {}", sym.name)
            }
        }
        SymbolKind::RelOp => rel_op_info(&sym.name)
            .map(|(sig, _)| format!(".{sig}"))
            .unwrap_or_else(|| format!(".{}", sym.name)),
        SymbolKind::Builtin => builtin_info(&sym.name)
            .map(|(sig, _)| sig.to_string())
            .unwrap_or_else(|| sym.name.clone()),
        SymbolKind::ScalarType => format!(
            "scalar {} // {}",
            sym.name,
            doc.dialect.as_dialect().name()
        ),
        SymbolKind::Struct => format!("struct {}", sym.name),
        SymbolKind::Enum => format!("enum {}", sym.name),
        SymbolKind::EnumVariant => match &sym.owner {
            Some(owner) => format!("{owner}::{}", sym.name),
            None => sym.name.clone(),
        },
        SymbolKind::TypeAlias => format!("type {}", sym.name),
        SymbolKind::TypeParam => format!("type parameter {}", sym.name),
        SymbolKind::StructField => match (sym.owner.as_deref(), ty) {
            (Some(owner), Some(t)) if !matches!(t, InfType::Error) => {
                format!("{owner}.{}: {t}", sym.name)
            }
            (Some(owner), _) => format!("{owner}.{}", sym.name),
            (None, Some(t)) if !matches!(t, InfType::Error) => format!("{}: {t}", sym.name),
            (None, _) => sym.name.clone(),
        },
        SymbolKind::Column => match ty {
            Some(t) if !matches!(t, InfType::Error) => format!("column {}: {t}", sym.name),
            _ => format!("column {}", sym.name),
        },
        SymbolKind::Local | SymbolKind::RowParam => match ty {
            Some(t) if !matches!(t, InfType::Error) => format!("{}: {t}", sym.name),
            _ => sym.name.clone(),
        },
        SymbolKind::Module => format!("module {}", sym.name),
    }
}

pub fn goto_definition(doc: &Document, pos: Position) -> Option<GotoDefinitionResponse> {
    let offset = pos_to_offset(&doc.line_index, &doc.text, pos);
    let (_, sym) = lookup_symbol_at_pos(doc, pos)?;
    if let Some(def_span) = sym.def_span {
        if !doc.is_defining_module(sym) {
            let sym_mod = sym.module.as_deref().unwrap_or(&[]);
            if let Some((target_path, target_text)) = doc.read_module_source(sym_mod)
                && let Some(target_uri) = path_to_uri(&target_path)
            {
                let target_idx = LineIndex::new(&target_text);
                return Some(GotoDefinitionResponse::Scalar(Location {
                    uri: target_uri,
                    range: span_to_range(&target_idx, &target_text, def_span),
                }));
            }
            return None;
        }
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: doc.uri.clone(),
            range: span_to_range(&doc.line_index, &doc.text, def_span),
        }));
    }
    let (schema_path, schema_text) = (doc.schema_path.as_ref()?, doc.schema_text.as_ref()?);
    let schema_uri = path_to_uri(schema_path)?;
    let schema_idx = LineIndex::new(schema_text);
    match sym.kind {
        SymbolKind::Table => {
            let span = find_ddl_symbol_span(schema_text, &sym.name, None)?;
            Some(GotoDefinitionResponse::Scalar(Location {
                uri: schema_uri,
                range: span_to_range(&schema_idx, schema_text, span),
            }))
        }
        SymbolKind::Column => {
            let table_name = sym.owner.clone().or_else(|| {
                let mut candidates: BTreeSet<String> = imported_table_names_at(doc, Some(offset))
                    .into_iter()
                    .collect();
                for rsym in doc.analysis.semantics.resolutions.values() {
                    if rsym.kind == SymbolKind::Table {
                        candidates.insert(rsym.name.clone());
                    }
                }
                let mut matches: Vec<String> = candidates
                    .into_iter()
                    .filter(|t| {
                        doc.catalog
                            .get(t.as_str())
                            .is_some_and(|ts| ts.columns.contains_key(&sym.name))
                    })
                    .collect();
                if matches.len() == 1 {
                    matches.pop()
                } else {
                    None
                }
            })?;
            let span = find_ddl_symbol_span(schema_text, &table_name, Some(&sym.name))?;
            Some(GotoDefinitionResponse::Scalar(Location {
                uri: schema_uri,
                range: span_to_range(&schema_idx, schema_text, span),
            }))
        }
        _ => None,
    }
}

fn imported_table_names_at(doc: &Document, offset: Option<usize>) -> Vec<String> {
    let mut wildcard = false;
    let mut explicit = BTreeSet::new();
    for item in &doc.analysis.program.items {
        match item {
            Item::Import(ast::ImportDecl::Table { name, .. }) => {
                explicit.insert(name.node.clone());
            }
            Item::Import(ast::ImportDecl::SchemaWildcard { .. }) => wildcard = true,
            Item::Fn(fd) => collect_imports_block(&fd.body, offset, &mut wildcard, &mut explicit),
            Item::Query(qd) => collect_imports_block(&qd.body, offset, &mut wildcard, &mut explicit),
            Item::Modify(md) => collect_imports_block(&md.body, offset, &mut wildcard, &mut explicit),
            Item::Suite(sd) => {
                for si in &sd.items {
                    if let ast::SuiteItem::Test(t) = si {
                        collect_imports_block(&t.body, offset, &mut wildcard, &mut explicit);
                    }
                }
            }
            _ => {}
        }
    }
    if wildcard {
        doc.catalog.tables.keys().cloned().collect()
    } else {
        explicit.into_iter().collect()
    }
}

fn collect_imports_block(
    block: &Block,
    offset: Option<usize>,
    wildcard: &mut bool,
    explicit: &mut BTreeSet<String>,
) {
    if let Some(off) = offset
        && !(block.span.start <= off && off <= block.span.end)
    {
        return;
    }
    for stmt in &block.stmts {
        match stmt {
            Stmt::Import(ast::ImportDecl::Table { name, span }) => {
                if offset.is_none_or(|off| span.start <= off) {
                    explicit.insert(name.node.clone());
                }
            }
            Stmt::Import(ast::ImportDecl::SchemaWildcard { span }) => {
                if offset.is_none_or(|off| span.start <= off) {
                    *wildcard = true;
                }
            }
            Stmt::Let { value, .. } | Stmt::Assign { value, .. } => {
                collect_imports_expr(value, offset, wildcard, explicit);
            }
            Stmt::LetElse {
                value, else_block, ..
            } => {
                collect_imports_expr(value, offset, wildcard, explicit);
                collect_imports_block(else_block, offset, wildcard, explicit);
            }
            Stmt::Return { value: Some(v), .. } => {
                collect_imports_expr(v, offset, wildcard, explicit);
            }
            Stmt::Expr { expr, .. } => collect_imports_expr(expr, offset, wildcard, explicit),
            _ => {}
        }
    }
    if let Some(tail) = &block.tail {
        collect_imports_expr(tail, offset, wildcard, explicit);
    }
}

fn collect_imports_expr(
    expr: &Expr,
    offset: Option<usize>,
    wildcard: &mut bool,
    explicit: &mut BTreeSet<String>,
) {
    if let Some(off) = offset
        && !(expr.span.start <= off && off <= expr.span.end)
    {
        return;
    }
    match &expr.kind {
        ExprKind::Block(b) => collect_imports_block(b, offset, wildcard, explicit),
        ExprKind::If {
            cond,
            then_block,
            else_expr,
        } => {
            collect_imports_expr(cond, offset, wildcard, explicit);
            collect_imports_block(then_block, offset, wildcard, explicit);
            if let Some(eb) = else_expr {
                collect_imports_expr(eb, offset, wildcard, explicit);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_expr,
            ..
        } => {
            collect_imports_expr(value, offset, wildcard, explicit);
            collect_imports_block(then_block, offset, wildcard, explicit);
            if let Some(eb) = else_expr {
                collect_imports_expr(eb, offset, wildcard, explicit);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_imports_expr(scrutinee, offset, wildcard, explicit);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_imports_expr(g, offset, wildcard, explicit);
                }
                collect_imports_expr(&arm.body, offset, wildcard, explicit);
            }
        }
        ExprKind::While { cond, body } => {
            collect_imports_expr(cond, offset, wildcard, explicit);
            collect_imports_block(body, offset, wildcard, explicit);
        }
        ExprKind::For { iter, body, .. } => {
            collect_imports_expr(iter, offset, wildcard, explicit);
            collect_imports_block(body, offset, wildcard, explicit);
        }
        ExprKind::ScriptLambda { body, .. } => {
            collect_imports_expr(body, offset, wildcard, explicit);
        }
        ExprKind::Call { callee, args } => {
            collect_imports_expr(callee, offset, wildcard, explicit);
            for a in args {
                collect_imports_expr(a, offset, wildcard, explicit);
            }
        }
        ExprKind::RelOp { base, op } => {
            collect_imports_expr(base, offset, wildcard, explicit);
            match op {
                RelOpCall::Named { args, .. } => {
                    for a in args {
                        collect_imports_expr(a, offset, wildcard, explicit);
                    }
                }
                RelOpCall::Insert {
                    source: ast::InsertSource::Expr(e),
                    ..
                } => collect_imports_expr(e, offset, wildcard, explicit),
                RelOpCall::OnConflict {
                    updater: Some(u), ..
                } => collect_imports_expr(u, offset, wildcard, explicit),
                _ => {}
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                if let Some(val) = &f.value {
                    collect_imports_expr(val, offset, wildcard, explicit);
                }
            }
        }
        ExprKind::RecordLit(fields) => {
            for (_, val) in fields {
                collect_imports_expr(val, offset, wildcard, explicit);
            }
        }
        ExprKind::ListLit(items) | ExprKind::TupleLit(items) => {
            for it in items {
                collect_imports_expr(it, offset, wildcard, explicit);
            }
        }
        ExprKind::Ascribe { expr: e, .. }
        | ExprKind::FieldAccess { base: e, .. }
        | ExprKind::TupleAccess { base: e, .. }
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::AddrOf(e)
        | ExprKind::Deref(e) => collect_imports_expr(e, offset, wildcard, explicit),
        ExprKind::Binary { left, right, .. } => {
            collect_imports_expr(left, offset, wildcard, explicit);
            collect_imports_expr(right, offset, wildcard, explicit);
        }
        _ => {}
    }
}

fn is_file_local(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Local | SymbolKind::RowParam | SymbolKind::TypeParam
    )
}

fn shorthand_matches_field(doc: &Document, sh: &ShorthandSite, sym: &Symbol) -> bool {
    if sym.kind != SymbolKind::StructField || sh.field_name != sym.name {
        return false;
    }
    let Some(owner) = sym.owner.as_deref() else {
        return false;
    };
    if let Some(resolved) = doc.analysis.semantics.resolutions.get(&sh.path_last_span) {
        resolved.kind == SymbolKind::Struct
            && resolved.name == owner
            && resolved.module == sym.module
    } else {
        sh.owner_name == owner && doc.is_defining_module(sym)
    }
}

fn spans_for_symbol(doc: &Document, sym: &Symbol, shorthands: &[ShorthandSite]) -> Vec<Span> {
    let mut spans = doc.analysis.semantics.references_to(sym);
    // Include struct-literal / struct-pattern shorthand sites when referencing a `StructField`
    // (because `check_expr` / `check_pattern` may overwrite `resolutions[span]` with the `Local`).
    if sym.kind == SymbolKind::StructField {
        for sh in shorthands {
            if shorthand_matches_field(doc, sh, sym) && !spans.contains(&sh.field_span) {
                spans.push(sh.field_span);
            }
        }
    }
    spans.sort_by_key(|s| (s.start, s.end));
    spans.dedup();
    spans
}

pub fn references(
    state: &WorldState,
    doc: &Document,
    pos: Position,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    let (_, sym) = lookup_symbol_at_pos(doc, pos)?;
    let docs = if is_file_local(sym.kind) {
        vec![DocRef::Open(doc)]
    } else {
        state.project_documents(doc, Some(sym))
    };

    let mut locations = Vec::new();
    for candidate in &docs {
        let mut shorthands = Vec::new();
        if sym.kind == SymbolKind::StructField {
            collect_shorthands_program(&candidate.analysis.program, &mut shorthands);
        }
        let mut spans = spans_for_symbol(candidate, sym, &shorthands);
        // Exclude `as <alias>` binding spans so an aliased import is counted once at its
        // imported symbol path rather than twice (goto-def and hover still resolve the alias).
        let alias_spans: BTreeSet<(usize, usize)> = candidate
            .analysis
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Import(ast::ImportDecl::ModuleOrSymbol {
                    alias: Some(a), ..
                }) => Some((a.span.start, a.span.end)),
                _ => None,
            })
            .collect();
        if !alias_spans.is_empty() {
            spans.retain(|s| !alias_spans.contains(&(s.start, s.end)));
        }
        if !include_declaration
            && candidate.is_defining_module(sym)
            && let Some(def_span) = sym.def_span
        {
            spans.retain(|s| *s != def_span);
        }
        for span in spans {
            locations.push(Location {
                uri: candidate.uri.clone(),
                range: span_to_range(&candidate.line_index, &candidate.text, span),
            });
        }
    }
    Some(locations)
}

pub fn document_highlight(doc: &Document, pos: Position) -> Option<Vec<DocumentHighlight>> {
    let (_, sym) = lookup_symbol_at_pos(doc, pos)?;
    let mut shorthands = Vec::new();
    if sym.kind == SymbolKind::StructField {
        collect_shorthands_program(&doc.analysis.program, &mut shorthands);
    }
    let spans = spans_for_symbol(doc, sym, &shorthands);
    Some(
        spans
            .into_iter()
            .map(|span| DocumentHighlight {
                range: span_to_range(&doc.line_index, &doc.text, span),
                kind: Some(if sym.def_span == Some(span) && doc.is_defining_module(sym) {
                    DocumentHighlightKind::WRITE
                } else {
                    DocumentHighlightKind::READ
                }),
            })
            .collect(),
    )
}

fn is_renameable(sym: &Symbol) -> bool {
    sym.def_span.is_some()
        && matches!(
            sym.kind,
            SymbolKind::Local
                | SymbolKind::RowParam
                | SymbolKind::Function
                | SymbolKind::Query
                | SymbolKind::Modify
                | SymbolKind::Struct
                | SymbolKind::Enum
                | SymbolKind::EnumVariant
                | SymbolKind::StructField
                | SymbolKind::TypeAlias
                | SymbolKind::TypeParam
        )
}

pub fn prepare_rename(doc: &Document, pos: Position) -> Option<PrepareRenameResponse> {
    let (span, sym) = lookup_symbol_at_pos(doc, pos)?;
    if !is_renameable(sym) {
        return None;
    }
    if doc.text.get(span.start..span.end) != Some(sym.name.as_str()) {
        return None;
    }
    Some(PrepareRenameResponse::RangeWithPlaceholder {
        range: span_to_range(&doc.line_index, &doc.text, span),
        placeholder: sym.name.clone(),
    })
}

pub fn rename(
    state: &WorldState,
    doc: &Document,
    pos: Position,
    new_name: &str,
) -> Result<Option<WorkspaceEdit>, String> {
    if !is_valid_ident(new_name) {
        return Err(format!("`{new_name}` is not a valid rpcql identifier"));
    }
    let Some((span, sym)) = lookup_symbol_at_pos(doc, pos) else {
        return Ok(None);
    };
    if !is_renameable(sym) {
        return Err(format!("cannot rename `{}` ({:?})", sym.name, sym.kind));
    }
    if doc.text.get(span.start..span.end) != Some(sym.name.as_str()) {
        return Err(format!(
            "cannot rename `{}` through an import alias; rename the original symbol instead",
            sym.name
        ));
    }

    let docs = if is_file_local(sym.kind) {
        vec![DocRef::Open(doc)]
    } else {
        state.project_documents(doc, Some(sym))
    };

    let mut changes = HashMap::new();
    for candidate in &docs {
        let mut shorthands = Vec::new();
        if matches!(sym.kind, SymbolKind::Local | SymbolKind::StructField) {
            collect_shorthands_program(&candidate.analysis.program, &mut shorthands);
        }
        let mut spans = spans_for_symbol(candidate, sym, &shorthands);
        // Skip local import-alias uses (e.g. `Alias` from `import m::Foo as Alias;`); the
        // original symbol span `Foo` in the import itself still matches and is renamed.
        spans.retain(|s| candidate.text.get(s.start..s.end) == Some(sym.name.as_str()));
        if spans.is_empty() {
            continue;
        }

        let shorthand_spans: BTreeSet<(usize, usize)> = shorthands
            .iter()
            .map(|sh| (sh.field_span.start, sh.field_span.end))
            .collect();

        let mut edits = Vec::with_capacity(spans.len());
        for span in spans {
            let is_sh = shorthand_spans.contains(&(span.start, span.end));
            let new_text = if is_sh && sym.kind == SymbolKind::Local {
                format!("{}: {new_name}", sym.name)
            } else if is_sh && sym.kind == SymbolKind::StructField {
                format!("{new_name}: {}", sym.name)
            } else {
                new_name.to_string()
            };
            edits.push(TextEdit {
                range: span_to_range(&candidate.line_index, &candidate.text, span),
                new_text,
            });
        }
        changes.insert(candidate.uri.clone(), edits);
    }

    Ok(Some(WorkspaceEdit {
        changes: Some(changes),
        ..WorkspaceEdit::default()
    }))
}

struct ShorthandSite {
    field_span: Span,
    path_last_span: Span,
    owner_name: String,
    field_name: String,
}

fn collect_shorthands_program(program: &ast::Program, out: &mut Vec<ShorthandSite>) {
    for item in &program.items {
        match item {
            Item::Fn(fd) => {
                for p in &fd.params {
                    collect_shorthands_pattern(&p.pattern, out);
                }
                collect_shorthands_block(&fd.body, out);
            }
            Item::Query(qd) => {
                for p in &qd.params {
                    collect_shorthands_pattern(&p.pattern, out);
                }
                collect_shorthands_block(&qd.body, out);
            }
            Item::Modify(md) => {
                for p in &md.params {
                    collect_shorthands_pattern(&p.pattern, out);
                }
                collect_shorthands_block(&md.body, out);
            }
            Item::Suite(sd) => {
                for si in &sd.items {
                    match si {
                        ast::SuiteItem::Db(db) => {
                            for tbl in &db.tables {
                                for row in &tbl.rows {
                                    for (_, e) in &row.node {
                                        collect_shorthands_expr(e, out);
                                    }
                                }
                            }
                        }
                        ast::SuiteItem::Test(t) => {
                            for p in &t.params {
                                collect_shorthands_pattern(&p.pattern, out);
                            }
                            collect_shorthands_block(&t.body, out);
                            if let Some(cases) = &t.cases {
                                for case in &cases.node {
                                    collect_shorthands_expr(&case.value, out);
                                }
                            }
                        }
                        ast::SuiteItem::ImportDb { .. } => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_shorthands_block(block: &Block, out: &mut Vec<ShorthandSite>) {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Let { pattern, value, .. } => {
                collect_shorthands_pattern(pattern, out);
                collect_shorthands_expr(value, out);
            }
            Stmt::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                collect_shorthands_pattern(pattern, out);
                collect_shorthands_expr(value, out);
                collect_shorthands_block(else_block, out);
            }
            Stmt::Assign { value, .. } => collect_shorthands_expr(value, out),
            Stmt::Return { value: Some(v), .. } => collect_shorthands_expr(v, out),
            Stmt::Seed(seed) => {
                for row in &seed.rows {
                    for (_, e) in &row.node {
                        collect_shorthands_expr(e, out);
                    }
                }
            }
            Stmt::Expr { expr, .. } => collect_shorthands_expr(expr, out),
            _ => {}
        }
    }
    if let Some(tail) = &block.tail {
        collect_shorthands_expr(tail, out);
    }
}

fn collect_shorthands_expr(expr: &Expr, out: &mut Vec<ShorthandSite>) {
    match &expr.kind {
        ExprKind::StructLit { path, fields } => {
            let last = path.last();
            for f in fields {
                if let Some(val) = &f.value {
                    collect_shorthands_expr(val, out);
                } else {
                    out.push(ShorthandSite {
                        field_span: f.name.span,
                        path_last_span: last.span,
                        owner_name: last.node.clone(),
                        field_name: f.name.node.clone(),
                    });
                }
            }
        }
        ExprKind::RecordLit(fields) => {
            for (_, val) in fields {
                collect_shorthands_expr(val, out);
            }
        }
        ExprKind::ListLit(items) | ExprKind::TupleLit(items) => {
            for it in items {
                collect_shorthands_expr(it, out);
            }
        }
        ExprKind::Ascribe { expr: e, .. }
        | ExprKind::FieldAccess { base: e, .. }
        | ExprKind::TupleAccess { base: e, .. }
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::AddrOf(e)
        | ExprKind::Deref(e) => collect_shorthands_expr(e, out),
        ExprKind::Binary { left, right, .. } => {
            collect_shorthands_expr(left, out);
            collect_shorthands_expr(right, out);
        }
        ExprKind::Call { callee, args } => {
            collect_shorthands_expr(callee, out);
            for a in args {
                collect_shorthands_expr(a, out);
            }
        }
        ExprKind::RelOp { base, op } => {
            collect_shorthands_expr(base, out);
            match op {
                RelOpCall::Named { args, .. } => {
                    for a in args {
                        collect_shorthands_expr(a, out);
                    }
                }
                RelOpCall::Insert {
                    source: ast::InsertSource::Expr(e),
                    ..
                } => collect_shorthands_expr(e, out),
                RelOpCall::OnConflict {
                    updater: Some(u), ..
                } => collect_shorthands_expr(u, out),
                _ => {}
            }
        }
        ExprKind::Block(b) => collect_shorthands_block(b, out),
        ExprKind::If {
            cond,
            then_block,
            else_expr,
        } => {
            collect_shorthands_expr(cond, out);
            collect_shorthands_block(then_block, out);
            if let Some(eb) = else_expr {
                collect_shorthands_expr(eb, out);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_expr,
        } => {
            collect_shorthands_pattern(pattern, out);
            collect_shorthands_expr(value, out);
            collect_shorthands_block(then_block, out);
            if let Some(eb) = else_expr {
                collect_shorthands_expr(eb, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_shorthands_expr(scrutinee, out);
            for arm in arms {
                collect_shorthands_pattern(&arm.pattern, out);
                if let Some(g) = &arm.guard {
                    collect_shorthands_expr(g, out);
                }
                collect_shorthands_expr(&arm.body, out);
            }
        }
        ExprKind::While { cond, body } => {
            collect_shorthands_expr(cond, out);
            collect_shorthands_block(body, out);
        }
        ExprKind::For {
            pattern,
            iter,
            body,
        } => {
            collect_shorthands_pattern(pattern, out);
            collect_shorthands_expr(iter, out);
            collect_shorthands_block(body, out);
        }
        ExprKind::ScriptLambda { params, body, .. } => {
            for p in params {
                collect_shorthands_pattern(&p.pattern, out);
            }
            collect_shorthands_expr(body, out);
        }
        _ => {}
    }
}

fn collect_shorthands_pattern(pat: &Pattern, out: &mut Vec<ShorthandSite>) {
    match &pat.kind {
        PatternKind::StructOrVariant { path, fields, .. } => {
            let last = path.last();
            for f in fields {
                if let Some(sub) = &f.pattern {
                    collect_shorthands_pattern(sub, out);
                } else {
                    out.push(ShorthandSite {
                        field_span: f.name.span,
                        path_last_span: last.span,
                        owner_name: last.node.clone(),
                        field_name: f.name.node.clone(),
                    });
                }
            }
        }
        PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
            for e in elems {
                collect_shorthands_pattern(e, out);
            }
        }
        PatternKind::TupleVariant { elems, .. } => {
            for e in elems {
                collect_shorthands_pattern(e, out);
            }
        }
        _ => {}
    }
}

#[allow(deprecated)]
pub fn document_symbols(doc: &Document) -> DocumentSymbolResponse {
    let mut symbols = Vec::new();
    for item in &doc.analysis.program.items {
        match item {
            Item::Import(ast::ImportDecl::Table { name, span }) => {
                symbols.push(DocumentSymbol {
                    name: format!("schema::{}", name.node),
                    detail: None,
                    kind: LspSymbolKind::NAMESPACE,
                    tags: None,
                    deprecated: None,
                    range: span_to_range(&doc.line_index, &doc.text, *span),
                    selection_range: span_to_range(&doc.line_index, &doc.text, name.span),
                    children: None,
                });
            }
            Item::Import(ast::ImportDecl::SchemaWildcard { span }) => {
                let r = span_to_range(&doc.line_index, &doc.text, *span);
                symbols.push(DocumentSymbol {
                    name: "schema::*".to_string(),
                    detail: None,
                    kind: LspSymbolKind::NAMESPACE,
                    tags: None,
                    deprecated: None,
                    range: r,
                    selection_range: r,
                    children: None,
                });
            }
            Item::Import(ast::ImportDecl::ModuleOrSymbol { path, alias, span }) => {
                let label = match alias {
                    Some(a) => format!("{} as {}", path.display(), a.node),
                    None => path.display(),
                };
                symbols.push(DocumentSymbol {
                    name: label,
                    detail: None,
                    kind: LspSymbolKind::NAMESPACE,
                    tags: None,
                    deprecated: None,
                    range: span_to_range(&doc.line_index, &doc.text, *span),
                    selection_range: span_to_range(&doc.line_index, &doc.text, path.span()),
                    children: None,
                });
            }
            Item::TypeAlias(ta) => symbols.push(DocumentSymbol {
                name: ta.name.node.clone(),
                detail: None,
                kind: LspSymbolKind::TYPE_PARAMETER,
                tags: None,
                deprecated: None,
                range: span_to_range(&doc.line_index, &doc.text, ta.span),
                selection_range: span_to_range(&doc.line_index, &doc.text, ta.name.span),
                children: None,
            }),
            Item::Struct(sd) => {
                let children = sd
                    .fields
                    .iter()
                    .map(|f| DocumentSymbol {
                        name: f.name.node.clone(),
                        detail: None,
                        kind: LspSymbolKind::FIELD,
                        tags: None,
                        deprecated: None,
                        range: span_to_range(&doc.line_index, &doc.text, f.span),
                        selection_range: span_to_range(&doc.line_index, &doc.text, f.name.span),
                        children: None,
                    })
                    .collect();
                symbols.push(DocumentSymbol {
                    name: sd.name.node.clone(),
                    detail: None,
                    kind: LspSymbolKind::STRUCT,
                    tags: None,
                    deprecated: None,
                    range: span_to_range(&doc.line_index, &doc.text, sd.span),
                    selection_range: span_to_range(&doc.line_index, &doc.text, sd.name.span),
                    children: Some(children),
                });
            }
            Item::Enum(ed) => {
                let children = ed
                    .variants
                    .iter()
                    .map(|v| DocumentSymbol {
                        name: v.name.node.clone(),
                        detail: None,
                        kind: LspSymbolKind::ENUM_MEMBER,
                        tags: None,
                        deprecated: None,
                        range: span_to_range(&doc.line_index, &doc.text, v.span),
                        selection_range: span_to_range(&doc.line_index, &doc.text, v.name.span),
                        children: None,
                    })
                    .collect();
                symbols.push(DocumentSymbol {
                    name: ed.name.node.clone(),
                    detail: None,
                    kind: LspSymbolKind::ENUM,
                    tags: None,
                    deprecated: None,
                    range: span_to_range(&doc.line_index, &doc.text, ed.span),
                    selection_range: span_to_range(&doc.line_index, &doc.text, ed.name.span),
                    children: Some(children),
                });
            }
            Item::Fn(fd) => symbols.push(DocumentSymbol {
                name: fd.name.node.clone(),
                detail: doc.analysis.semantics.signatures.get(&fd.name.span).cloned(),
                kind: LspSymbolKind::FUNCTION,
                tags: None,
                deprecated: None,
                range: span_to_range(&doc.line_index, &doc.text, fd.span),
                selection_range: span_to_range(&doc.line_index, &doc.text, fd.name.span),
                children: None,
            }),
            Item::Query(qd) => symbols.push(DocumentSymbol {
                name: qd.name.node.clone(),
                detail: doc.analysis.semantics.signatures.get(&qd.name.span).cloned(),
                kind: LspSymbolKind::METHOD,
                tags: None,
                deprecated: None,
                range: span_to_range(&doc.line_index, &doc.text, qd.span),
                selection_range: span_to_range(&doc.line_index, &doc.text, qd.name.span),
                children: None,
            }),
            Item::Modify(md) => symbols.push(DocumentSymbol {
                name: md.name.node.clone(),
                detail: doc.analysis.semantics.signatures.get(&md.name.span).cloned(),
                kind: LspSymbolKind::EVENT,
                tags: None,
                deprecated: None,
                range: span_to_range(&doc.line_index, &doc.text, md.span),
                selection_range: span_to_range(&doc.line_index, &doc.text, md.name.span),
                children: None,
            }),
            Item::Suite(sd) => {
                let mut children = Vec::new();
                for item in &sd.items {
                    match item {
                        ast::SuiteItem::Db(db) => children.push(DocumentSymbol {
                            name: db.name.node.clone(),
                            detail: db
                                .parent
                                .as_ref()
                                .map(|p| format!("db from {}", p.display()))
                                .or_else(|| Some("db".to_string())),
                            kind: LspSymbolKind::OBJECT,
                            tags: None,
                            deprecated: None,
                            range: span_to_range(&doc.line_index, &doc.text, db.span),
                            selection_range: span_to_range(&doc.line_index, &doc.text, db.name.span),
                            children: None,
                        }),
                        ast::SuiteItem::Test(t) => children.push(DocumentSymbol {
                            name: t.name.node.clone(),
                            detail: t.using_db.as_ref().map(|u| format!("using {}", u.display())),
                            kind: LspSymbolKind::FUNCTION,
                            tags: None,
                            deprecated: None,
                            range: span_to_range(&doc.line_index, &doc.text, t.span),
                            selection_range: span_to_range(&doc.line_index, &doc.text, t.name.span),
                            children: None,
                        }),
                        ast::SuiteItem::ImportDb { .. } => {}
                    }
                }
                symbols.push(DocumentSymbol {
                    name: sd.name.node.clone(),
                    detail: Some("suite".to_string()),
                    kind: LspSymbolKind::NAMESPACE,
                    tags: None,
                    deprecated: None,
                    range: span_to_range(&doc.line_index, &doc.text, sd.span),
                    selection_range: span_to_range(&doc.line_index, &doc.text, sd.name.span),
                    children: Some(children),
                });
            }
        }
    }
    DocumentSymbolResponse::Nested(symbols)
}

pub fn completion(doc: &Document, pos: Position) -> Option<CompletionResponse> {
    let offset = pos_to_offset(&doc.line_index, &doc.text, pos);

    // Dot completion from recovered incomplete `foo.`.
    if let Some(dc) = doc.analysis.semantics.dot_completion_at(offset) {
        let mut items = Vec::new();
        let (receiver, is_materialized) = match &dc.receiver_type {
            InfType::Materialized(inner) => (inner.as_ref(), true),
            other => (other, false),
        };
        let caps = doc.dialect.as_dialect().capabilities();
        match receiver {
            InfType::Struct { id, name, args } => {
                for (label, detail) in find_struct_fields(doc, *id, name, args, is_materialized) {
                    items.push(CompletionItem {
                        label,
                        kind: Some(CompletionItemKind::FIELD),
                        detail,
                        ..CompletionItem::default()
                    });
                }
            }
            InfType::Record(fields) => {
                for (fname, fty) in fields {
                    let detail = if is_materialized {
                        materialize_inf_type(fty.clone()).to_string()
                    } else {
                        fty.to_string()
                    };
                    items.push(CompletionItem {
                        label: fname.clone(),
                        kind: Some(CompletionItemKind::FIELD),
                        detail: Some(detail),
                        ..CompletionItem::default()
                    });
                }
            }
            InfType::Rel(_) => {
                for (name, sig, _) in REL_OPS {
                    if !op_supported_by_dialect(name, caps) {
                        continue;
                    }
                    items.push(CompletionItem {
                        label: (*name).to_string(),
                        kind: Some(CompletionItemKind::METHOD),
                        detail: Some((*sig).to_string()),
                        ..CompletionItem::default()
                    });
                }
            }
            InfType::First(_) | InfType::One(_) => {
                if caps.row_locking {
                    for (name, sig, _) in REL_OPS {
                        if matches!(*name, "lock_for_update" | "lock_for_share") {
                            items.push(CompletionItem {
                                label: (*name).to_string(),
                                kind: Some(CompletionItemKind::METHOD),
                                detail: Some((*sig).to_string()),
                                ..CompletionItem::default()
                            });
                        }
                    }
                }
            }
            InfType::Mod(_) => {
                for (name, sig, _) in MOD_OPS {
                    if !op_supported_by_dialect(name, caps) {
                        continue;
                    }
                    items.push(CompletionItem {
                        label: (*name).to_string(),
                        kind: Some(CompletionItemKind::METHOD),
                        detail: Some((*sig).to_string()),
                        ..CompletionItem::default()
                    });
                }
            }
            _ => {}
        }
        return Some(CompletionResponse::Array(items));
    }

    // `::` completion (`import schema::` or `[mod::]Enum::`).
    let prefix = &doc.text[..doc.text.floor_char_boundary(offset.min(doc.text.len()))];
    if let Some(before_colons) = prefix
        .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
        .strip_suffix("::")
    {
        let (segments, before_path) = trailing_path_segments(before_colons);
        if segments.as_slice() == ["schema"] {
            let mut items = Vec::new();
            let in_import = before_path
                .trim_end()
                .strip_suffix("import")
                .is_some_and(|head| {
                    head.chars()
                        .next_back()
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                });
            if in_import {
                items.push(CompletionItem {
                    label: "*".to_string(),
                    kind: Some(CompletionItemKind::KEYWORD),
                    detail: Some("Import all tables".to_string()),
                    ..CompletionItem::default()
                });
            }
            for (tname, ts) in &doc.catalog.tables {
                items.push(CompletionItem {
                    label: tname.clone(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some(format!("table ({} columns)", ts.columns.len())),
                    ..CompletionItem::default()
                });
            }
            return Some(CompletionResponse::Array(items));
        }
        if segments.len() == 1 {
            let qualifier = segments[0];
            if let Some(items) = enum_variant_completions(&doc.analysis.program, qualifier) {
                return Some(CompletionResponse::Array(items));
            }
            if let Some((mod_path, orig_name)) = resolve_imported_symbol(doc, qualifier)
                && let Some(ext) = doc.analyze_external_module(&mod_path)
                && let Some(items) = enum_variant_completions(&ext.program, &orig_name)
            {
                return Some(CompletionResponse::Array(items));
            }
        } else if segments.len() >= 2 {
            let mod_prefix = &segments[..segments.len() - 1];
            let enum_name = segments[segments.len() - 1];
            let mod_path = resolve_module_prefix(doc, mod_prefix);
            if let Some(ext) = doc.analyze_external_module(&mod_path) {
                let items = enum_variant_completions(&ext.program, enum_name).unwrap_or_default();
                return Some(CompletionResponse::Array(items));
            }
        }
    }

    // General completion: definitions in scope, imported tables, dialect scalars/fns, builtins, keywords.
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    for (span, sym) in &doc.analysis.semantics.definitions {
        if matches!(sym.kind, SymbolKind::Local | SymbolKind::RowParam) && span.start > offset {
            continue;
        }
        if matches!(sym.kind, SymbolKind::StructField | SymbolKind::EnumVariant) {
            continue;
        }
        if !seen.insert(sym.name.clone()) {
            continue;
        }
        let kind = match sym.kind {
            SymbolKind::Local | SymbolKind::RowParam => CompletionItemKind::VARIABLE,
            SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify => {
                CompletionItemKind::FUNCTION
            }
            SymbolKind::Struct => CompletionItemKind::STRUCT,
            SymbolKind::Enum => CompletionItemKind::ENUM,
            SymbolKind::TypeAlias | SymbolKind::TypeParam => CompletionItemKind::TYPE_PARAMETER,
            _ => CompletionItemKind::TEXT,
        };
        items.push(CompletionItem {
            label: sym.name.clone(),
            kind: Some(kind),
            detail: doc
                .analysis
                .semantics
                .signatures
                .get(span)
                .cloned()
                .or_else(|| doc.analysis.semantics.expr_types.get(span).map(|t| t.to_string())),
            ..CompletionItem::default()
        });
    }
    for item in &doc.analysis.program.items {
        let Item::Import(ast::ImportDecl::ModuleOrSymbol { path, alias, .. }) = item else {
            continue;
        };
        let label = alias
            .as_ref()
            .map_or(&path.last().node, |a| &a.node)
            .clone();
        let Some(sym) = doc
            .analysis
            .semantics
            .resolutions
            .get(&path.last().span)
            .or_else(|| doc.analysis.semantics.resolutions.get(&path.span()))
        else {
            continue;
        };
        if !seen.insert(label.clone()) {
            continue;
        }
        let kind = match sym.kind {
            SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify => {
                CompletionItemKind::FUNCTION
            }
            SymbolKind::Struct => CompletionItemKind::STRUCT,
            SymbolKind::Enum => CompletionItemKind::ENUM,
            SymbolKind::TypeAlias => CompletionItemKind::TYPE_PARAMETER,
            SymbolKind::Module => CompletionItemKind::MODULE,
            _ => CompletionItemKind::TEXT,
        };
        let detail = match sym.kind {
            SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify => {
                lookup_callable_signature(doc, sym)
            }
            SymbolKind::Module => Some(format!("module {}", sym.name)),
            _ => Some(format!("imported from {}", path.display())),
        };
        items.push(CompletionItem {
            label,
            kind: Some(kind),
            detail,
            ..CompletionItem::default()
        });
    }
    for tname in imported_table_names_at(doc, Some(offset)) {
        if seen.insert(tname.clone()) {
            items.push(CompletionItem {
                label: tname,
                kind: Some(CompletionItemKind::MODULE),
                detail: Some("table".to_string()),
                ..CompletionItem::default()
            });
        }
    }
    for scalar in doc.dialect.as_dialect().scalar_types() {
        if seen.insert(scalar.to_string()) {
            items.push(CompletionItem {
                label: scalar.to_string(),
                kind: Some(CompletionItemKind::TYPE_PARAMETER),
                detail: Some(format!("scalar ({})", doc.dialect.as_dialect().name())),
                ..CompletionItem::default()
            });
        }
    }
    for (fname, sig) in doc.dialect.as_dialect().scalar_fns() {
        if seen.insert(fname.to_string()) {
            let params: Vec<String> = sig.params.iter().map(|t| t.to_string()).collect();
            items.push(CompletionItem {
                label: fname.to_string(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some(format!("fn {fname}({}) -> {}", params.join(", "), sig.ret)),
                ..CompletionItem::default()
            });
        }
    }
    for &(name, sig, _) in BUILTINS {
        if seen.insert(name.to_string()) {
            items.push(CompletionItem {
                label: name.to_string(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some(sig.to_string()),
                ..CompletionItem::default()
            });
        }
    }
    for &kw in KEYWORDS {
        if seen.insert(kw.to_string()) {
            items.push(CompletionItem {
                label: kw.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                ..CompletionItem::default()
            });
        }
    }

    Some(CompletionResponse::Array(items))
}

fn lookup_callable_signature(doc: &Document, sym: &Symbol) -> Option<String> {
    let def_span = sym.def_span?;
    if doc.is_defining_module(sym) {
        doc.analysis.semantics.signatures.get(&def_span).cloned()
    } else {
        let mod_path = sym.module.as_deref()?;
        let ext = doc.analyze_external_module(mod_path)?;
        ext.semantics.signatures.get(&def_span).cloned()
    }
}

fn op_supported_by_dialect(name: &str, caps: Capabilities) -> bool {
    match name {
        "lock_for_update" | "lock_for_share" => caps.row_locking,
        "outer_join" => caps.full_outer_join,
        "returning" => caps.returning,
        _ => true,
    }
}

fn materialize_inf_type(ty: InfType) -> InfType {
    match ty {
        InfType::Rel(inner) => InfType::list(materialize_inf_type(*inner)),
        InfType::First(inner) => InfType::maybe(materialize_inf_type(*inner)),
        InfType::One(inner) => materialize_inf_type(*inner),
        InfType::Mod(inner) => match *inner {
            InfType::Rel(row) => InfType::list(materialize_inf_type(*row)),
            other => materialize_inf_type(other),
        },
        InfType::Maybe(inner) => InfType::maybe(materialize_inf_type(*inner)),
        InfType::List(inner) => InfType::list(materialize_inf_type(*inner)),
        InfType::Tuple(items) => {
            InfType::Tuple(items.into_iter().map(materialize_inf_type).collect())
        }
        InfType::Record(fields) => InfType::Record(
            fields
                .into_iter()
                .map(|(k, v)| (k, materialize_inf_type(v)))
                .collect(),
        ),
        InfType::Materialized(inner) => InfType::materialized(*inner),
        other => other,
    }
}

fn fields_from_struct(
    sd: &ast::StructDecl,
    semantics: &SemanticIndex,
    args: &[InfType],
    is_materialized: bool,
) -> Vec<(String, Option<String>)> {
    sd.fields
        .iter()
        .map(|f| {
            let detail = semantics.expr_types.get(&f.name.span).map(|ty| {
                let mut resolved = if args.is_empty() {
                    ty.clone()
                } else {
                    ty.substitute_params(args)
                };
                if is_materialized {
                    resolved = materialize_inf_type(resolved);
                }
                resolved.to_string()
            });
            (f.name.node.clone(), detail)
        })
        .collect()
}

fn find_struct_fields(
    doc: &Document,
    id: StructId,
    name: &str,
    args: &[InfType],
    is_materialized: bool,
) -> Vec<(String, Option<String>)> {
    let local = doc.analysis.program.items.iter().find_map(|it| match it {
        Item::Struct(s) if s.name.node == name => Some(s),
        _ => None,
    });
    let mut direct_mods: Vec<Vec<String>> = Vec::new();
    let mut seen_mods: BTreeSet<Vec<String>> = BTreeSet::new();
    for sym in doc.analysis.semantics.resolutions.values() {
        if sym.kind == SymbolKind::Struct
            && sym.name == name
            && !doc.is_defining_module(sym)
            && let Some(m) = &sym.module
            && !m.is_empty()
            && seen_mods.insert(m.clone())
        {
            direct_mods.push(m.clone());
        }
    }
    for item in &doc.analysis.program.items {
        if let Item::Import(ast::ImportDecl::ModuleOrSymbol { path, .. }) = item
            && path.segments.len() >= 2
            && path.last().node == name
        {
            let parent: Vec<String> = path.segments[..path.segments.len() - 1]
                .iter()
                .map(|s| s.node.clone())
                .collect();
            if parent != doc.module_path && seen_mods.insert(parent.clone()) {
                direct_mods.push(parent);
            }
        }
    }
    if let Some(sd) = local {
        if direct_mods.is_empty() {
            return fields_from_struct(sd, &doc.analysis.semantics, args, is_materialized);
        }
        if let Some(owner_mod) = doc.resolve_struct_module_by_id(id) {
            if owner_mod == doc.module_path {
                return fields_from_struct(sd, &doc.analysis.semantics, args, is_materialized);
            }
            if let Some(ext) = doc.analyze_external_module(&owner_mod)
                && let Some(esd) = ext.program.items.iter().find_map(|it| match it {
                    Item::Struct(s) if s.name.node == name => Some(s),
                    _ => None,
                })
            {
                return fields_from_struct(esd, &ext.semantics, args, is_materialized);
            }
        }
        return fields_from_struct(sd, &doc.analysis.semantics, args, is_materialized);
    }
    for m in &direct_mods {
        if let Some(ext) = doc.analyze_external_module(m)
            && let Some(esd) = ext.program.items.iter().find_map(|it| match it {
                Item::Struct(s) if s.name.node == name => Some(s),
                _ => None,
            })
        {
            return fields_from_struct(esd, &ext.semantics, args, is_materialized);
        }
    }
    let mut other_mods: Vec<Vec<String>> = Vec::new();
    for sym in doc.analysis.semantics.resolutions.values() {
        if !doc.is_defining_module(sym)
            && let Some(m) = &sym.module
            && !m.is_empty()
            && seen_mods.insert(m.clone())
        {
            other_mods.push(m.clone());
        }
    }
    for m in &other_mods {
        if let Some(ext) = doc.analyze_external_module(m)
            && let Some(esd) = ext.program.items.iter().find_map(|it| match it {
                Item::Struct(s) if s.name.node == name => Some(s),
                _ => None,
            })
        {
            return fields_from_struct(esd, &ext.semantics, args, is_materialized);
        }
    }
    Vec::new()
}

fn trailing_ident_start(text: &str) -> usize {
    text.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map(|p| p + text[p..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0)
}

fn trailing_path_segments(text: &str) -> (Vec<&str>, &str) {
    let mut segments = Vec::new();
    let mut rest = text;
    loop {
        let start = trailing_ident_start(rest);
        let seg = &rest[start..];
        if seg.is_empty() {
            break;
        }
        segments.push(seg);
        if let Some(prev) = rest[..start].strip_suffix("::") {
            rest = prev;
        } else {
            rest = &rest[..start];
            break;
        }
    }
    segments.reverse();
    (segments, rest)
}

fn resolve_module_alias(doc: &Document, name: &str) -> Option<Vec<String>> {
    for item in &doc.analysis.program.items {
        if let Item::Import(ast::ImportDecl::ModuleOrSymbol { path, alias, .. }) = item {
            let local_name = alias.as_ref().map_or(&path.last().node, |a| &a.node);
            if local_name == name {
                let segs: Vec<String> = path.segments.iter().map(|s| s.node.clone()).collect();
                if doc.read_module_source(&segs).is_some() {
                    return Some(segs);
                }
            }
        }
    }
    None
}

fn resolve_module_prefix(doc: &Document, prefix: &[&str]) -> Vec<String> {
    if prefix.len() == 1
        && let Some(aliased) = resolve_module_alias(doc, prefix[0])
    {
        return aliased;
    }
    prefix.iter().map(|s| (*s).to_string()).collect()
}

fn resolve_imported_symbol(doc: &Document, local: &str) -> Option<(Vec<String>, String)> {
    for item in &doc.analysis.program.items {
        if let Item::Import(ast::ImportDecl::ModuleOrSymbol { path, alias, .. }) = item
            && path.segments.len() >= 2
        {
            let local_name = alias.as_ref().map_or(&path.last().node, |a| &a.node);
            if local_name == local {
                let parent: Vec<String> = path.segments[..path.segments.len() - 1]
                    .iter()
                    .map(|s| s.node.clone())
                    .collect();
                return Some((parent, path.last().node.clone()));
            }
        }
    }
    None
}

fn enum_variant_completions(program: &ast::Program, name: &str) -> Option<Vec<CompletionItem>> {
    let ed = program.items.iter().find_map(|it| match it {
        Item::Enum(e) if e.name.node == name => Some(e),
        _ => None,
    })?;
    Some(
        ed.variants
            .iter()
            .map(|v| CompletionItem {
                label: v.name.node.clone(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                detail: Some(format!("{}::{}", ed.name.node, v.name.node)),
                ..CompletionItem::default()
            })
            .collect(),
    )
}

fn find_callable_in_semantics(
    semantics: &SemanticIndex,
    name: &str,
) -> Option<(String, Option<String>)> {
    semantics
        .definitions
        .iter()
        .find(|(_, s)| {
            s.name == name
                && matches!(s.kind, SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify)
        })
        .and_then(|(span, s)| {
            semantics
                .signatures
                .get(span)
                .map(|sig| (sig.clone(), s.doc.clone()))
        })
}

pub fn signature_help(doc: &Document, pos: Position) -> Option<SignatureHelp> {
    let offset = doc
        .text
        .floor_char_boundary(pos_to_offset(&doc.line_index, &doc.text, pos).min(doc.text.len()));
    let mut stack: Vec<(char, usize, u32)> = Vec::new();
    for tok in &doc.analysis.tokens {
        if tok.span.start >= offset {
            break;
        }
        match tok.kind {
            TokenKind::LParen => stack.push(('(', tok.span.start, 0)),
            TokenKind::LBracket => stack.push(('[', tok.span.start, 0)),
            TokenKind::LBrace => stack.push(('{', tok.span.start, 0)),
            TokenKind::RParen => pop_matching(&mut stack, '('),
            TokenKind::RBracket => pop_matching(&mut stack, '['),
            TokenKind::RBrace => pop_matching(&mut stack, '{'),
            TokenKind::Comma => {
                if let Some((_, _, commas)) = stack.last_mut() {
                    *commas += 1;
                }
            }
            _ => {}
        }
    }
    let &('(', open, commas) = stack.last()? else {
        return None;
    };
    let prefix = &doc.text[..offset];
    let before = prefix[..open].trim_end();
    let callee_start = trailing_ident_start(before);
    let callee = &before[callee_start..];
    if callee.is_empty() {
        return None;
    }
    let head = before[..callee_start].trim_end();
    let is_method = head.ends_with('.');
    let is_qualified = head.ends_with("::");

    let (label, documentation) = if is_method {
        let (sig, d) = rel_op_info(callee)?;
        (sig.to_string(), Some(d.to_string()))
    } else if !is_qualified && let Some((sig, d)) = builtin_info(callee) {
        (sig.to_string(), Some(d.to_string()))
    } else if !is_qualified && let Some(sig) = doc.dialect.as_dialect().scalar_fn_sig(callee) {
        let params: Vec<String> = sig.params.iter().map(|t| t.to_string()).collect();
        (
            format!("fn {callee}({}) -> {}", params.join(", "), sig.ret),
            None,
        )
    } else if let Some((_, sym)) = doc.analysis.semantics.symbol_at(callee_start)
        && matches!(
            sym.kind,
            SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify
        )
        && let Some(sig) = lookup_callable_signature(doc, sym)
    {
        (sig, sym.doc.clone())
    } else if let Some(before_colons) = head.strip_suffix("::") {
        let (segments, _) = trailing_path_segments(before_colons);
        if segments.is_empty() {
            return None;
        }
        let mod_path = resolve_module_prefix(doc, &segments);
        let ext = doc.analyze_external_module(&mod_path)?;
        find_callable_in_semantics(&ext.semantics, callee)?
    } else {
        doc.analysis
            .semantics
            .definitions
            .iter()
            .find(|(_, s)| {
                s.name == callee
                    && doc.is_defining_module(s)
                    && matches!(s.kind, SymbolKind::Function | SymbolKind::Query | SymbolKind::Modify)
            })
            .and_then(|(span, s)| {
                doc.analysis
                    .semantics
                    .signatures
                    .get(span)
                    .map(|sig| (sig.clone(), s.doc.clone()))
            })
            .or_else(|| {
                let (mod_path, orig_name) = resolve_imported_symbol(doc, callee)?;
                let ext = doc.analyze_external_module(&mod_path)?;
                find_callable_in_semantics(&ext.semantics, &orig_name)
            })?
    };

    let params = extract_paren_params(&label)
        .into_iter()
        .map(|p| ParameterInformation {
            label: ParameterLabel::Simple(p),
            documentation: None,
        })
        .collect();

    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: documentation.map(lsp_types::Documentation::String),
            parameters: Some(params),
            active_parameter: Some(commas),
        }],
        active_signature: Some(0),
        active_parameter: Some(commas),
    })
}

fn pop_matching(stack: &mut Vec<(char, usize, u32)>, open: char) {
    if let Some(pos) = stack.iter().rposition(|(d, _, _)| *d == open) {
        stack.truncate(pos);
    }
}

fn extract_paren_params(sig: &str) -> Vec<String> {
    let Some(start) = sig.find('(') else {
        return Vec::new();
    };
    let rest = &sig[start + 1..];
    let mut depth = 0usize;
    let mut end = rest.len();
    let mut prev = None;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' if depth == 0 => {
                end = i;
                break;
            }
            '>' if matches!(prev, Some('-' | '=')) => {}
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
        prev = Some(ch);
    }
    let inner = rest[..end].trim();
    if inner.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur_start = 0;
    depth = 0;
    prev = None;
    for (i, ch) in inner.char_indices() {
        match ch {
            '(' | '[' | '{' | '<' => depth += 1,
            '>' if matches!(prev, Some('-' | '=')) => {}
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(inner[cur_start..i].trim().to_string());
                cur_start = i + 1;
            }
            _ => {}
        }
        prev = Some(ch);
    }
    out.push(inner[cur_start..].trim().to_string());
    out
}

pub fn folding_ranges(doc: &Document) -> Vec<FoldingRange> {
    let mut out = Vec::new();
    for item in &doc.analysis.program.items {
        let span = item.span();
        let (sl, _) = doc.line_index.line_col_utf16(&doc.text, span.start);
        let (el, _) = doc.line_index.line_col_utf16(&doc.text, span.end);
        if el > sl {
            out.push(FoldingRange {
                start_line: sl,
                start_character: None,
                end_line: el,
                end_character: None,
                kind: Some(FoldingRangeKind::Region),
                collapsed_text: None,
            });
        }
    }
    for comment in &doc.analysis.comments {
        if comment.is_block {
            let (sl, _) = doc.line_index.line_col_utf16(&doc.text, comment.span.start);
            let (el, _) = doc.line_index.line_col_utf16(&doc.text, comment.span.end);
            if el > sl {
                out.push(FoldingRange {
                    start_line: sl,
                    start_character: None,
                    end_line: el,
                    end_character: None,
                    kind: Some(FoldingRangeKind::Comment),
                    collapsed_text: None,
                });
            }
        }
    }
    out
}

pub fn inlay_hints(doc: &Document, range: Range) -> Vec<InlayHint> {
    let mut out = Vec::new();
    for item in &doc.analysis.program.items {
        match item {
            Item::Fn(fd) => {
                if fd.ret_type.is_none() {
                    push_return_hint(doc, fd.name.span, fd.body.span, range, &mut out);
                }
                collect_hints_block(doc, &fd.body, range, &mut out);
            }
            Item::Query(qd) => {
                if qd.ret_type.is_none() {
                    push_return_hint(doc, qd.name.span, qd.body.span, range, &mut out);
                }
                collect_hints_block(doc, &qd.body, range, &mut out);
            }
            Item::Modify(md) => {
                if md.ret_type.is_none() {
                    push_return_hint(doc, md.name.span, md.body.span, range, &mut out);
                }
                collect_hints_block(doc, &md.body, range, &mut out);
            }
            Item::Suite(sd) => {
                for si in &sd.items {
                    if let ast::SuiteItem::Test(t) = si {
                        collect_hints_block(doc, &t.body, range, &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn push_return_hint(
    doc: &Document,
    name_span: Span,
    body_span: Span,
    visible: Range,
    out: &mut Vec<InlayHint>,
) {
    let Some(ret_ty) = doc.analysis.semantics.return_types.get(&name_span) else {
        return;
    };
    if matches!(ret_ty, InfType::Error | InfType::Var(_)) {
        return;
    }
    let slice = &doc.text[name_span.end.min(doc.text.len())..body_span.start.min(doc.text.len())];
    let Some(rel_rparen) = slice.rfind(')') else {
        return;
    };
    let anchor = name_span.end + rel_rparen + 1;
    let (line, col) = doc.line_index.line_col_utf16(&doc.text, anchor);
    let pos = Position::new(line, col);
    if !ranges_overlap(Range::new(pos, pos), visible) {
        return;
    }
    out.push(InlayHint {
        position: pos,
        label: InlayHintLabel::String(format!(" -> {}", format_hint_type(ret_ty))),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        padding_right: Some(false),
        data: None,
    });
}

fn push_binding_hint(doc: &Document, span: Span, name: &str, visible: Range, out: &mut Vec<InlayHint>) {
    if name == "_" {
        return;
    }
    let Some(ty) = doc.analysis.semantics.expr_types.get(&span) else {
        return;
    };
    if matches!(ty, InfType::Error | InfType::Var(_)) {
        return;
    }
    let (line, col) = doc.line_index.line_col_utf16(&doc.text, span.end);
    let pos = Position::new(line, col);
    if !ranges_overlap(Range::new(pos, pos), visible) {
        return;
    }
    out.push(InlayHint {
        position: pos,
        label: InlayHintLabel::String(format!(": {}", format_hint_type(ty))),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        padding_right: None,
        data: None,
    });
}

fn format_hint_type(ty: &InfType) -> String {
    match ty {
        InfType::Record(fields) if fields.len() > 4 => {
            let preview: Vec<String> = fields
                .iter()
                .take(4)
                .map(|(k, v)| format!("{k}: {v}"))
                .collect();
            format!("{{ {}, ... (+{}) }}", preview.join(", "), fields.len() - 4)
        }
        InfType::Rel(inner) => format!("rel {}", format_hint_type(inner)),
        InfType::Mod(inner) => format!("mod {}", format_hint_type(inner)),
        other => other.to_string(),
    }
}

fn collect_hints_block(doc: &Document, block: &Block, visible: Range, out: &mut Vec<InlayHint>) {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Let {
                pattern,
                ty: None,
                value,
                ..
            } => {
                collect_hints_pattern(doc, pattern, visible, out);
                collect_hints_expr(doc, value, visible, out);
            }
            Stmt::LetElse {
                pattern,
                ty: None,
                value,
                else_block,
                ..
            } => {
                collect_hints_pattern(doc, pattern, visible, out);
                collect_hints_expr(doc, value, visible, out);
                collect_hints_block(doc, else_block, visible, out);
            }
            Stmt::Let { value, .. } | Stmt::Assign { value, .. } => {
                collect_hints_expr(doc, value, visible, out);
            }
            Stmt::LetElse {
                value, else_block, ..
            } => {
                collect_hints_expr(doc, value, visible, out);
                collect_hints_block(doc, else_block, visible, out);
            }
            Stmt::Return { value: Some(v), .. } => collect_hints_expr(doc, v, visible, out),
            Stmt::Expr { expr, .. } => collect_hints_expr(doc, expr, visible, out),
            _ => {}
        }
    }
    if let Some(tail) = &block.tail {
        collect_hints_expr(doc, tail, visible, out);
    }
}

fn collect_hints_cb(doc: &Document, cb: &QueryCallback, visible: Range, out: &mut Vec<InlayHint>) {
    if cb.ty.is_none() {
        collect_hints_pattern(doc, &cb.pattern, visible, out);
    }
}

fn collect_hints_pattern(doc: &Document, pat: &Pattern, visible: Range, out: &mut Vec<InlayHint>) {
    match &pat.kind {
        PatternKind::Binding(ident) => push_binding_hint(doc, ident.span, &ident.node, visible, out),
        PatternKind::Tuple(elems) | PatternKind::TupleVariant { elems, .. } => {
            for e in elems {
                collect_hints_pattern(doc, e, visible, out);
            }
        }
        PatternKind::StructOrVariant { fields, .. } => {
            for f in fields {
                if let Some(sub) = &f.pattern {
                    collect_hints_pattern(doc, sub, visible, out);
                }
            }
        }
        PatternKind::Or(alts) => {
            if let Some(first) = alts.first() {
                collect_hints_pattern(doc, first, visible, out);
            }
        }
        _ => {}
    }
}

fn collect_hints_expr(doc: &Document, expr: &Expr, visible: Range, out: &mut Vec<InlayHint>) {
    match &expr.kind {
        ExprKind::RelOp { base, op } => {
            collect_hints_expr(doc, base, visible, out);
            match op {
                RelOpCall::GroupBy { proj, .. }
                | RelOpCall::Aggregate { proj, .. }
                | RelOpCall::Window { proj, .. } => {
                    collect_hints_cb(doc, proj, visible, out);
                }
                RelOpCall::Insert {
                    source: ast::InsertSource::Expr(e),
                    ..
                } => collect_hints_expr(doc, e, visible, out),
                RelOpCall::OnConflict {
                    updater: Some(u), ..
                } => collect_hints_expr(doc, u, visible, out),
                RelOpCall::Named { args, .. } => {
                    for a in args {
                        collect_hints_expr(doc, a, visible, out);
                    }
                }
                _ => {}
            }
        }
        ExprKind::QueryCallback(cb) => collect_hints_cb(doc, cb, visible, out),
        ExprKind::ScriptLambda { body, .. } => collect_hints_expr(doc, body, visible, out),
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                if let Some(val) = &f.value {
                    collect_hints_expr(doc, val, visible, out);
                }
            }
        }
        ExprKind::RecordLit(fields) => {
            for (_, val) in fields {
                collect_hints_expr(doc, val, visible, out);
            }
        }
        ExprKind::ListLit(items) | ExprKind::TupleLit(items) => {
            for it in items {
                collect_hints_expr(doc, it, visible, out);
            }
        }
        ExprKind::Ascribe { expr: e, .. }
        | ExprKind::FieldAccess { base: e, .. }
        | ExprKind::TupleAccess { base: e, .. }
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::AddrOf(e)
        | ExprKind::Deref(e) => collect_hints_expr(doc, e, visible, out),
        ExprKind::Binary { left, right, .. } => {
            collect_hints_expr(doc, left, visible, out);
            collect_hints_expr(doc, right, visible, out);
        }
        ExprKind::Call { callee, args } => {
            collect_hints_expr(doc, callee, visible, out);
            for a in args {
                collect_hints_expr(doc, a, visible, out);
            }
        }
        ExprKind::Block(b) => collect_hints_block(doc, b, visible, out),
        ExprKind::If {
            cond,
            then_block,
            else_expr,
        } => {
            collect_hints_expr(doc, cond, visible, out);
            collect_hints_block(doc, then_block, visible, out);
            if let Some(eb) = else_expr {
                collect_hints_expr(doc, eb, visible, out);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_expr,
        } => {
            collect_hints_pattern(doc, pattern, visible, out);
            collect_hints_expr(doc, value, visible, out);
            collect_hints_block(doc, then_block, visible, out);
            if let Some(eb) = else_expr {
                collect_hints_expr(doc, eb, visible, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_hints_expr(doc, scrutinee, visible, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_hints_expr(doc, g, visible, out);
                }
                collect_hints_expr(doc, &arm.body, visible, out);
            }
        }
        ExprKind::While { cond, body } => {
            collect_hints_expr(doc, cond, visible, out);
            collect_hints_block(doc, body, visible, out);
        }
        ExprKind::For {
            pattern,
            iter,
            body,
        } => {
            collect_hints_pattern(doc, pattern, visible, out);
            collect_hints_expr(doc, iter, visible, out);
            collect_hints_block(doc, body, visible, out);
        }
        _ => {}
    }
}

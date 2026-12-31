//! Opt-in semantic side-table populated by the typechecker for editor / LSP tooling
//! (hover, go-to-definition, find-references, and dot-completion) without bloating
//! `CompiledModule` or affecting its serialized `content_hash`.

use crate::infer::{InfType, TypeCtx};
use rpcql_core::Span;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Local,
    RowParam,
    Table,
    Column,
    Function,
    Query,
    Modify,
    Struct,
    Enum,
    EnumVariant,
    StructField,
    TypeAlias,
    TypeParam,
    Builtin,
    RelOp,
    ScalarType,
    DialectFn,
    Module,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    /// Definition span in the current `.rpcql` file (`None` for external schema tables/columns,
    /// builtins, dialect scalar types, and dialect functions).
    pub def_span: Option<Span>,
    /// Enclosing struct, enum, or table name for fields, variants, and columns.
    pub owner: Option<String>,
    pub doc: Option<String>,
    /// Module where this symbol is defined (`None` or empty for the current/entry module,
    /// or `Some(path)` for a cross-file module).
    pub module: Option<Vec<String>>,
}

/// Recorded when an expression ends in an incomplete trailing `.` (e.g. `row.` or `opts.`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotCompletion {
    /// Zero-width span immediately after the `.`.
    pub cursor: Span,
    /// Resolved type of the receiver expression (auto-dereferenced in script mode).
    pub receiver_type: InfType,
    /// True when the incomplete member access occurred inside a query expression (`qexpr`).
    pub in_query_expr: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SemanticIndex {
    /// Resolved inferred types keyed by AST expression / field / identifier span.
    pub expr_types: HashMap<Span, InfType>,
    /// Resolved symbol targets keyed by reference identifier span.
    pub resolutions: HashMap<Span, Symbol>,
    /// Declaration name spans mapped to the symbols they introduce.
    pub definitions: Vec<(Span, Symbol)>,
    /// Incomplete member-access receivers (`foo.`) collected for dot-completion.
    pub dot_completions: Vec<DotCompletion>,
    /// Formatted signatures for `fn`, `query`, and `modify` declarations keyed by their name span.
    pub signatures: HashMap<Span, String>,
    /// Resolved return types for `fn`, `query`, and `modify` declarations keyed by their name span.
    pub return_types: HashMap<Span, InfType>,
}

impl SemanticIndex {
    pub(crate) fn record_expr_type(&mut self, span: Span, ty: InfType) {
        self.expr_types.entry(span).or_insert(ty);
    }

    pub(crate) fn record_resolution(&mut self, span: Span, symbol: Symbol) {
        self.resolutions.insert(span, symbol);
    }

    pub(crate) fn record_definition(&mut self, span: Span, symbol: Symbol) {
        self.definitions.push((span, symbol));
    }

    pub(crate) fn record_dot_completion(
        &mut self,
        cursor: Span,
        receiver_type: InfType,
        in_query_expr: bool,
    ) {
        self.dot_completions.push(DotCompletion {
            cursor,
            receiver_type,
            in_query_expr,
        });
    }

    pub(crate) fn resolve_all(&mut self, tctx: &mut TypeCtx) {
        for ty in self.expr_types.values_mut() {
            *ty = tctx.deep_resolve(ty);
        }
        for dc in &mut self.dot_completions {
            dc.receiver_type = tctx.deep_resolve(&dc.receiver_type);
        }
        for rt in self.return_types.values_mut() {
            *rt = tctx.deep_resolve(rt);
        }
    }

    /// Returns the innermost expression span containing `offset` and its resolved [`InfType`].
    pub fn type_at(&self, offset: usize) -> Option<(Span, &InfType)> {
        self.expr_types
            .iter()
            .filter(|(span, _)| span_contains(**span, offset))
            .min_by_key(|(span, _)| span.end.saturating_sub(span.start))
            .map(|(span, ty)| (*span, ty))
    }

    /// Returns the innermost symbol reference or definition containing `offset`.
    pub fn symbol_at(&self, offset: usize) -> Option<(Span, &Symbol)> {
        let mut best: Option<(Span, &Symbol)> = None;
        for (span, sym) in &self.resolutions {
            if span_contains(*span, offset) && is_tighter(*span, best.map(|(s, _)| s)) {
                best = Some((*span, sym));
            }
        }
        for (span, sym) in &self.definitions {
            if span_contains(*span, offset) && is_tighter(*span, best.map(|(s, _)| s)) {
                best = Some((*span, sym));
            }
        }
        best
    }

    /// Returns an incomplete dot-completion site matching `offset` (immediately after `.`).
    pub fn dot_completion_at(&self, offset: usize) -> Option<&DotCompletion> {
        self.dot_completions
            .iter()
            .find(|dc| dc.cursor.start <= offset && offset <= dc.cursor.end)
    }

    /// Returns all spans (definitions and references) that refer to `target`, sorted by start.
    pub fn references_to(&self, target: &Symbol) -> Vec<Span> {
        let mut spans = Vec::new();
        for (span, sym) in &self.definitions {
            if same_symbol(sym, target) {
                spans.push(*span);
            }
        }
        for (span, sym) in &self.resolutions {
            if same_symbol(sym, target) && !spans.contains(span) {
                spans.push(*span);
            }
        }
        spans.sort_by_key(|s| (s.start, s.end));
        spans
    }
}

fn span_contains(span: Span, offset: usize) -> bool {
    if span.start == span.end {
        offset == span.start
    } else {
        span.start <= offset && offset < span.end
    }
}

fn is_tighter(candidate: Span, current: Option<Span>) -> bool {
    match current {
        None => true,
        Some(cur) => candidate.end.saturating_sub(candidate.start) < cur.end.saturating_sub(cur.start),
    }
}

fn same_symbol(a: &Symbol, b: &Symbol) -> bool {
    a.kind == b.kind
        && a.name == b.name
        && a.def_span == b.def_span
        && a.owner == b.owner
        && a.module == b.module
}

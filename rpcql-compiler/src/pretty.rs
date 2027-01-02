use crate::ast::*;
use crate::diag::CompileResult;
use crate::lexer::{self, Comment};
use crate::parser;
use crate::token::TokenKind;
use rpcql_core::{BinOp, Literal, SortDir, Span, UnOp, UnknownsOrder};
use std::borrow::Cow;
use std::fmt::Write;

/// Formats an identifier, prefixing `r#` when it matches a reserved keyword.
pub fn fmt_ident(s: &str) -> Cow<'_, str> {
    if TokenKind::keyword(s).is_some() {
        Cow::Owned(format!("r#{s}"))
    } else {
        Cow::Borrowed(s)
    }
}

/// Pretty-prints a parsed or constructed AST `Program` into canonical rpcql source text.
pub fn pretty_program(program: &Program) -> String {
    pretty_program_with_comments(program, &[])
}

/// Pretty-prints `program` while re-inserting non-doc `comments` (from [`lexer::lex_lossy`])
/// at the nearest preceding item, statement, or block boundary so comments are never dropped.
pub fn pretty_program_with_comments(program: &Program, comments: &[Comment]) -> String {
    let mut p = Printer {
        out: String::new(),
        indent: 0,
        comments,
        next_comment: 0,
    };
    p.print_program(program);
    p.flush_comments_before(usize::MAX);
    p.out
}

/// Formats valid `rpcql` source text while preserving both doc comments and non-doc comments.
pub fn format_source(source: &str) -> CompileResult<String> {
    let lex_out = lexer::lex_lossy(source);
    if !lex_out.errors.is_empty() {
        return Err(lex_out.errors);
    }
    let program = parser::parse(lex_out.tokens)?;
    Ok(pretty_program_with_comments(&program, &lex_out.comments))
}

/// Returns a clone of `program` with all `Span`s zeroed and `-0.0` normalized to `0.0`
/// for structural AST comparison (e.g. round-trip tests).
pub fn strip_spans(program: &Program) -> Program {
    let mut p = program.clone();
    zero_program(&mut p);
    p
}

struct Printer<'a> {
    out: String,
    indent: usize,
    comments: &'a [Comment],
    next_comment: usize,
}

impl Printer<'_> {
    fn write_ident(&mut self, s: &str) {
        if TokenKind::keyword(s).is_some() {
            self.out.push_str("r#");
        }
        self.out.push_str(s);
    }

    fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    fn has_comments_before(&self, pos: usize) -> bool {
        self.comments
            .get(self.next_comment)
            .is_some_and(|c| c.span.start < pos)
    }

    fn flush_comments_before(&mut self, pos: usize) {
        while let Some(comment) = self.comments.get(self.next_comment) {
            if comment.span.start >= pos {
                break;
            }
            self.write_indent();
            self.out.push_str(&comment.text);
            self.out.push('\n');
            self.next_comment += 1;
        }
    }

    fn write_doc(&mut self, doc: &Option<String>) {
        if let Some(d) = doc {
            for line in d.split('\n') {
                self.write_indent();
                if line.is_empty() {
                    self.out.push_str("///\n");
                } else {
                    self.out.push_str("/// ");
                    self.out.push_str(line);
                    self.out.push('\n');
                }
            }
        }
    }

    fn print_program(&mut self, program: &Program) {
        for (i, item) in program.items.iter().enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            self.flush_comments_before(item.span().start);
            self.print_item(item);
        }
    }

    fn print_item(&mut self, item: &Item) {
        match item {
            Item::Import(imp) => {
                self.print_import(imp);
                self.out.push('\n');
            }
            Item::TypeAlias(ta) => {
                self.write_doc(&ta.doc);
                self.out.push_str("type ");
                self.write_ident(&ta.name.node);
                self.print_type_params(&ta.type_params);
                self.out.push_str(" = ");
                self.print_type_expr(&ta.ty);
                self.out.push_str(";\n");
            }
            Item::Struct(sd) => {
                self.write_doc(&sd.doc);
                self.out.push_str("struct ");
                self.write_ident(&sd.name.node);
                self.print_type_params(&sd.type_params);
                self.out.push(' ');
                self.print_struct_fields(&sd.fields);
                self.out.push('\n');
            }
            Item::Enum(ed) => {
                self.write_doc(&ed.doc);
                self.out.push_str("enum ");
                self.write_ident(&ed.name.node);
                self.print_type_params(&ed.type_params);
                self.out.push_str(" {\n");
                self.indent += 1;
                for v in &ed.variants {
                    self.write_doc(&v.doc);
                    self.write_indent();
                    self.write_ident(&v.name.node);
                    match &v.kind {
                        EnumVariantKind::Unit => {}
                        EnumVariantKind::Tuple(tys) => {
                            self.out.push('(');
                            for (i, t) in tys.iter().enumerate() {
                                if i > 0 {
                                    self.out.push_str(", ");
                                }
                                self.print_type_expr(t);
                            }
                            self.out.push(')');
                        }
                        EnumVariantKind::Struct(fields) => {
                            self.out.push(' ');
                            self.print_struct_fields(fields);
                        }
                    }
                    self.out.push_str(",\n");
                }
                self.indent -= 1;
                self.out.push_str("}\n");
            }
            Item::Fn(fd) => {
                self.write_doc(&fd.doc);
                self.out.push_str("fn ");
                self.write_ident(&fd.name.node);
                self.print_type_params(&fd.type_params);
                self.print_params(&fd.params);
                if let Some(rt) = &fd.ret_type {
                    self.out.push_str(" -> ");
                    self.print_type_expr(rt);
                }
                self.out.push(' ');
                self.print_block(&fd.body);
                self.out.push('\n');
            }
            Item::Query(qd) => {
                self.write_doc(&qd.doc);
                self.out.push_str("query ");
                self.write_ident(&qd.name.node);
                self.print_type_params(&qd.type_params);
                self.print_params(&qd.params);
                if let Some(rt) = &qd.ret_type {
                    self.out.push_str(" -> ");
                    self.print_type_expr(rt);
                }
                self.out.push(' ');
                self.print_block(&qd.body);
                self.out.push('\n');
            }
            Item::Modify(md) => {
                self.write_doc(&md.doc);
                self.out.push_str("modify ");
                self.write_ident(&md.name.node);
                self.print_type_params(&md.type_params);
                self.print_params(&md.params);
                if let Some(rt) = &md.ret_type {
                    self.out.push_str(" -> ");
                    self.print_type_expr(rt);
                }
                self.out.push(' ');
                self.print_block(&md.body);
                self.out.push('\n');
            }
            Item::Suite(sd) => {
                self.write_doc(&sd.doc);
                self.out.push_str("suite ");
                self.write_ident(&sd.name.node);
                self.out.push_str(" {\n");
                for item in &sd.items {
                    match item {
                        SuiteItem::ImportDb { path, alias, .. } => {
                            self.out.push_str("    import ");
                            self.print_type_path(path);
                            if let Some(a) = alias {
                                self.out.push_str(" as ");
                                self.write_ident(&a.node);
                            }
                            self.out.push_str(";\n");
                        }
                        SuiteItem::Db(db) => {
                            self.out.push_str("    db ");
                            self.write_ident(&db.name.node);
                            if let Some(parent) = &db.parent {
                                self.out.push_str(" from ");
                                self.print_type_path(parent);
                            }
                            self.out.push_str(" {\n");
                            for tbl in &db.tables {
                                self.out.push_str("        ");
                                self.print_seed_table_block(tbl);
                                self.out.push('\n');
                            }
                            self.out.push_str("    }\n");
                        }
                        SuiteItem::Test(t) => {
                            self.out.push_str("    test ");
                            self.write_ident(&t.name.node);
                            self.print_params(&t.params);
                            if let Some(u) = &t.using_db {
                                self.out.push_str(" using ");
                                self.print_type_path(u);
                            }
                            self.out.push(' ');
                            self.print_block(&t.body);
                            if let Some(cases) = &t.cases {
                                self.out.push_str(" params {\n");
                                for c in &cases.node {
                                    self.out.push_str("        ");
                                    self.print_literal(&Literal::String(c.label.node.clone()));
                                    self.out.push_str(": ");
                                    self.print_expr(&c.value, false);
                                    self.out.push_str(",\n");
                                }
                                self.out.push_str("    }");
                            }
                            self.out.push('\n');
                        }
                    }
                }
                self.out.push_str("}\n");
            }
        }
    }

    fn print_import(&mut self, imp: &ImportDecl) {
        match imp {
            ImportDecl::Table { name, .. } => {
                self.out.push_str("import schema::");
                self.write_ident(&name.node);
                self.out.push(';');
            }
            ImportDecl::ModuleOrSymbol { path, alias, .. } => {
                self.out.push_str("import ");
                self.print_type_path(path);
                if let Some(a) = alias {
                    self.out.push_str(" as ");
                    self.write_ident(&a.node);
                }
                self.out.push(';');
            }
        }
    }

    fn print_type_params(&mut self, params: &[Ident]) {
        if !params.is_empty() {
            self.out.push('<');
            for (i, p) in params.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.write_ident(&p.node);
            }
            self.out.push('>');
        }
    }

    fn print_struct_fields(&mut self, fields: &[StructField]) {
        if fields.is_empty() {
            self.out.push_str("{}");
            return;
        }
        self.out.push_str("{\n");
        self.indent += 1;
        for f in fields {
            self.write_doc(&f.doc);
            self.write_indent();
            self.write_ident(&f.name.node);
            self.out.push_str(": ");
            self.print_type_expr(&f.ty);
            self.out.push_str(",\n");
        }
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn print_params(&mut self, params: &[Param]) {
        self.out.push('(');
        for (i, p) in params.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.print_pattern(&p.pattern);
            self.out.push_str(": ");
            self.print_type_expr(&p.ty);
        }
        self.out.push(')');
    }

    fn print_type_path(&mut self, path: &TypePath) {
        for (i, seg) in path.segments.iter().enumerate() {
            if i > 0 {
                self.out.push_str("::");
            }
            self.write_ident(&seg.node);
        }
    }

    fn print_type_expr(&mut self, ty: &TypeExpr) {
        match &ty.kind {
            TypeExprKind::Named { path, args } => {
                self.print_type_path(path);
                if !args.is_empty() {
                    self.out.push('<');
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_type_expr(a);
                    }
                    self.out.push('>');
                }
            }
            TypeExprKind::Typeof(e) => {
                self.out.push_str("typeof(");
                self.print_expr(e, false);
                self.out.push(')');
            }
            TypeExprKind::Rowof(e) => {
                self.out.push_str("rowof(");
                self.print_expr(e, false);
                self.out.push(')');
            }
            TypeExprKind::Record(fields) => {
                self.out.push('{');
                for (i, (name, fty)) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.write_ident(&name.node);
                    self.out.push_str(": ");
                    self.print_type_expr(fty);
                }
                self.out.push('}');
            }
            TypeExprKind::RecordUpdate { base, clauses } => {
                let need_paren = matches!(
                    base.kind,
                    TypeExprKind::Fn { .. }
                        | TypeExprKind::Callback { .. }
                        | TypeExprKind::Rel(_)
                        | TypeExprKind::Mod(_)
                        | TypeExprKind::Ptr(_)
                );
                if need_paren {
                    self.out.push('(');
                }
                self.print_type_expr(base);
                if need_paren {
                    self.out.push(')');
                }
                self.out.push_str(" {");
                for (i, c) in clauses.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    match c {
                        RecordTypeClause::Assign { name, ty } => {
                            self.write_ident(&name.node);
                            self.out.push_str(": ");
                            self.print_type_expr(ty);
                        }
                        RecordTypeClause::Remove(name) => {
                            self.out.push('-');
                            self.write_ident(&name.node);
                        }
                        RecordTypeClause::Rename { from, to } => {
                            self.write_ident(&from.node);
                            self.out.push_str(" => ");
                            self.write_ident(&to.node);
                        }
                    }
                }
                self.out.push('}');
            }
            TypeExprKind::Tuple(items) => {
                self.out.push('(');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_type_expr(it);
                }
                if items.len() == 1 {
                    self.out.push(',');
                }
                self.out.push(')');
            }
            TypeExprKind::Unit => self.out.push_str("()"),
            TypeExprKind::Rel(inner) => {
                self.out.push_str("rel ");
                let need_paren = matches!(
                    inner.kind,
                    TypeExprKind::Fn { .. }
                        | TypeExprKind::Callback { .. }
                        | TypeExprKind::Rel(_)
                        | TypeExprKind::Mod(_)
                        | TypeExprKind::Ptr(_)
                );
                if need_paren {
                    self.out.push('(');
                }
                self.print_type_expr(inner);
                if need_paren {
                    self.out.push(')');
                }
            }
            TypeExprKind::Mod(inner) => {
                self.out.push_str("mod ");
                let need_paren = matches!(
                    inner.kind,
                    TypeExprKind::Fn { .. }
                        | TypeExprKind::Callback { .. }
                        | TypeExprKind::Mod(_)
                        | TypeExprKind::Ptr(_)
                );
                if need_paren {
                    self.out.push('(');
                }
                self.print_type_expr(inner);
                if need_paren {
                    self.out.push(')');
                }
            }
            TypeExprKind::Ptr(inner) => {
                self.out.push('*');
                self.print_type_expr(inner);
            }
            TypeExprKind::Fn { params, ret } => {
                self.out.push_str("fn(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_type_expr(p);
                }
                self.out.push_str(") -> ");
                self.print_type_expr(ret);
            }
            TypeExprKind::Callback { param, ret } => {
                self.out.push('\\');
                self.print_type_expr(param);
                self.out.push_str(" -> ");
                self.print_type_expr(ret);
            }
        }
    }

    fn print_pattern(&mut self, pat: &Pattern) {
        match &pat.kind {
            PatternKind::Wildcard => self.out.push('_'),
            PatternKind::Binding(ident) => self.write_ident(&ident.node),
            PatternKind::Literal(lit) => self.print_literal(lit),
            PatternKind::Tuple(elems) => {
                self.out.push('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_pattern(e);
                }
                if elems.len() == 1 {
                    self.out.push(',');
                }
                self.out.push(')');
            }
            PatternKind::StructOrVariant { path, fields, rest } => {
                self.print_type_path(path);
                self.out.push_str(" {");
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.write_ident(&f.name.node);
                    if let Some(sub) = &f.pattern {
                        self.out.push_str(": ");
                        self.print_pattern(sub);
                    }
                }
                if *rest {
                    if !fields.is_empty() {
                        self.out.push_str(", ");
                    }
                    self.out.push_str("..");
                }
                self.out.push('}');
            }
            PatternKind::TupleVariant { path, elems } => {
                self.print_type_path(path);
                self.out.push('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_pattern(e);
                }
                self.out.push(')');
            }
            PatternKind::UnitVariant(path) => self.print_type_path(path),
            PatternKind::Or(alts) => {
                for (i, a) in alts.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(" | ");
                    }
                    let need_paren = matches!(a.kind, PatternKind::Or(_));
                    if need_paren {
                        self.out.push('(');
                    }
                    self.print_pattern(a);
                    if need_paren {
                        self.out.push(')');
                    }
                }
            }
        }
    }

    fn print_block(&mut self, block: &Block) {
        if block.stmts.is_empty() && block.tail.is_none() && !self.has_comments_before(block.span.end) {
            self.out.push_str("{}");
            return;
        }
        self.out.push_str("{\n");
        self.indent += 1;
        for stmt in &block.stmts {
            self.flush_comments_before(stmt.span().start);
            self.write_indent();
            self.print_stmt(stmt);
            self.out.push('\n');
        }
        if let Some(tail) = &block.tail {
            self.flush_comments_before(tail.span.start);
            self.write_indent();
            self.print_expr(tail, false);
            self.out.push('\n');
        }
        self.flush_comments_before(block.span.end);
        self.indent -= 1;
        self.write_indent();
        self.out.push('}');
    }

    fn print_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Empty(_) => self.out.push(';'),
            Stmt::Import(imp) => self.print_import(imp),
            Stmt::Seed(seed) => {
                self.out.push_str("seed ");
                self.print_seed_table_block(seed);
                self.out.push(';');
            }
            Stmt::Let {
                pattern,
                ty,
                value,
                mutable,
                ..
            } => {
                self.out.push_str(if *mutable { "var " } else { "let " });
                self.print_pattern(pattern);
                if let Some(t) = ty {
                    self.out.push_str(": ");
                    self.print_type_expr(t);
                }
                self.out.push_str(" = ");
                self.print_expr(value, false);
                self.out.push(';');
            }
            Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                ..
            } => {
                self.out.push_str("let ");
                self.print_pattern(pattern);
                if let Some(t) = ty {
                    self.out.push_str(": ");
                    self.print_type_expr(t);
                }
                self.out.push_str(" = ");
                if value.is_block_like() {
                    self.out.push('(');
                    self.print_expr(value, false);
                    self.out.push(')');
                } else {
                    self.print_expr(value, false);
                }
                self.out.push_str(" else ");
                self.print_block(else_block);
                self.out.push(';');
            }
            Stmt::Assign { target, value, .. } => {
                self.print_lvalue(target);
                self.out.push_str(" = ");
                self.print_expr(value, false);
                self.out.push(';');
            }
            Stmt::Return { value, .. } => {
                self.out.push_str("return");
                if let Some(v) = value {
                    self.out.push(' ');
                    self.print_expr(v, false);
                }
                self.out.push(';');
            }
            Stmt::Break(_) => self.out.push_str("break;"),
            Stmt::Continue(_) => self.out.push_str("continue;"),
            Stmt::Expr { expr, has_semi, .. } => {
                self.print_expr(expr, false);
                if *has_semi {
                    self.out.push(';');
                }
            }
        }
    }

    fn print_lvalue(&mut self, lv: &LValue) {
        match lv {
            LValue::Local(i) => self.write_ident(&i.node),
            LValue::Deref(inner) => {
                self.out.push('*');
                self.print_lvalue(inner);
            }
            LValue::Field { base, field } => {
                let need_paren = matches!(base.as_ref(), LValue::Deref(_));
                if need_paren {
                    self.out.push('(');
                }
                self.print_lvalue(base);
                if need_paren {
                    self.out.push(')');
                }
                self.out.push('.');
                self.write_ident(&field.node);
            }
        }
    }

    fn print_literal(&mut self, lit: &Literal) {
        match lit {
            Literal::Int(v) => {
                let _ = write!(self.out, "{v}");
            }
            Literal::Float(v) => {
                let v = if *v == 0.0 { 0.0 } else { *v };
                let _ = write!(self.out, "{v:?}");
            }
            Literal::String(s) => {
                self.out.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => self.out.push_str("\\\""),
                        '\\' => self.out.push_str("\\\\"),
                        '\n' => self.out.push_str("\\n"),
                        '\r' => self.out.push_str("\\r"),
                        '\t' => self.out.push_str("\\t"),
                        '\0' => self.out.push_str("\\0"),
                        c if c.is_control() => {
                            let _ = write!(self.out, "\\u{{{:x}}}", c as u32);
                        }
                        c => self.out.push(c),
                    }
                }
                self.out.push('"');
            }
            Literal::Bool(true) => self.out.push_str("true"),
            Literal::Bool(false) => self.out.push_str("false"),
            Literal::Unknown => self.out.push_str("unknown"),
            Literal::Unit => self.out.push_str("()"),
        }
    }

    fn print_expr(&mut self, expr: &Expr, no_brace: bool) {
        match &expr.kind {
            ExprKind::Literal(lit) => self.print_literal(lit),
            ExprKind::Path(path) => {
                if path.segments.len() == 2 && path.segments[0].node == "schema" {
                    self.out.push_str("schema::");
                    self.write_ident(&path.segments[1].node);
                } else {
                    self.print_type_path(path);
                }
            }
            ExprKind::ModNoop => self.out.push_str("mod::noop"),
            ExprKind::RecordLit(fields) => {
                self.out.push_str("{ ");
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.write_ident(&f.name.node);
                    if let Some(v) = &f.value {
                        self.out.push_str(": ");
                        self.print_expr(v, false);
                    }
                }
                // Trailing comma keeps a single-field shorthand record literal distinct from a block.
                if fields.len() == 1 && fields[0].value.is_none() {
                    self.out.push(',');
                }
                self.out.push_str(" }");
            }
            ExprKind::StructLit { path, fields } => {
                if no_brace {
                    self.out.push('(');
                }
                self.print_type_path(path);
                self.out.push_str(" {");
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.write_ident(&f.name.node);
                    if let Some(v) = &f.value {
                        self.out.push_str(": ");
                        self.print_expr(v, false);
                    }
                }
                self.out.push('}');
                if no_brace {
                    self.out.push(')');
                }
            }
            ExprKind::ListLit(items) => {
                self.out.push('[');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_expr(it, false);
                }
                self.out.push(']');
            }
            ExprKind::TupleLit(items) => {
                self.out.push('(');
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_expr(it, false);
                }
                if items.len() == 1 {
                    self.out.push(',');
                }
                self.out.push(')');
            }
            ExprKind::Ascribe { expr, ty } => {
                self.out.push('(');
                self.print_expr(expr, false);
                self.out.push_str(" : ");
                self.print_type_expr(ty);
                self.out.push(')');
            }
            ExprKind::FieldAccess { base, field } => {
                self.print_postfix_base(base, no_brace, true);
                self.out.push('.');
                self.write_ident(&field.node);
            }
            ExprKind::TupleAccess { base, index, .. } => {
                self.print_postfix_base(base, no_brace, true);
                let _ = write!(self.out, ".{index}");
            }
            ExprKind::Call { callee, args } => {
                // Calling a struct field `s.f` must be printed `(s.f)(...)` so it isn't parsed as a `RelOp`.
                if matches!(callee.kind, ExprKind::FieldAccess { .. }) {
                    self.out.push('(');
                    self.print_expr(callee, false);
                    self.out.push(')');
                } else {
                    self.print_postfix_base(callee, no_brace, false);
                }
                self.out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_expr(a, false);
                }
                self.out.push(')');
            }
            ExprKind::RelOp { base, op } => {
                self.print_postfix_base(base, no_brace, false);
                self.out.push('.');
                match op {
                    RelOpCall::GroupBy { keys, proj, .. } => {
                        self.out.push_str("group_by(");
                        for k in keys {
                            self.out.push(':');
                            self.write_ident(&k.node);
                            self.out.push_str(", ");
                        }
                        self.print_query_callback(proj);
                        self.out.push(')');
                    }
                    RelOpCall::Aggregate { proj, .. } => {
                        self.out.push_str("aggregate(");
                        self.print_query_callback(proj);
                        self.out.push(')');
                    }
                    RelOpCall::Window {
                        partition_by,
                        order_by,
                        frame,
                        proj,
                        ..
                    } => {
                        self.out.push_str("window(");
                        if !partition_by.is_empty() {
                            self.out.push_str("partition(");
                            for (i, k) in partition_by.iter().enumerate() {
                                if i > 0 {
                                    self.out.push_str(", ");
                                }
                                self.out.push(':');
                                self.write_ident(&k.node);
                            }
                            self.out.push_str("), ");
                        }
                        if !order_by.is_empty() {
                            self.out.push_str("sort(");
                            self.print_sort_keys(order_by);
                            self.out.push_str("), ");
                        }
                        if let Some(f) = frame {
                            let mode = match f.node.mode {
                                rpcql_core::WindowFrameMode::Rows => "rows",
                                rpcql_core::WindowFrameMode::Range => "range",
                            };
                            self.out.push_str(mode);
                            self.out.push('(');
                            self.print_window_bound(f.node.start);
                            self.out.push_str("..=");
                            self.print_window_bound(f.node.end);
                            self.out.push_str("), ");
                        }
                        self.print_query_callback(proj);
                        self.out.push(')');
                    }
                    RelOpCall::Sort { keys, .. } => {
                        self.out.push_str("sort(");
                        self.print_sort_keys(keys);
                        self.out.push(')');
                    }
                    RelOpCall::Insert { source, .. } => {
                        self.out.push_str("insert(");
                        match source {
                            InsertSource::Record { items, .. } => {
                                self.print_record_lit_items(items);
                            }
                            InsertSource::Expr(expr) => {
                                let need_paren = matches!(expr.kind, ExprKind::Block(_));
                                if need_paren {
                                    self.out.push('(');
                                }
                                self.print_expr(expr, false);
                                if need_paren {
                                    self.out.push(')');
                                }
                            }
                        }
                        self.out.push(')');
                    }
                    RelOpCall::OnConflict {
                        target, updater, ..
                    } => {
                        self.out.push_str("on_conflict(");
                        for (i, field) in target.iter().enumerate() {
                            if i > 0 {
                                self.out.push_str(", ");
                            }
                            self.out.push(':');
                            self.write_ident(&field.node);
                        }
                        if let Some(upd) = updater {
                            if !target.is_empty() {
                                self.out.push_str(", ");
                            }
                            self.print_expr(upd, false);
                        }
                        self.out.push(')');
                    }
                    RelOpCall::Named { name, args, .. } => {
                        self.write_ident(&name.node);
                        self.out.push('(');
                        for (i, a) in args.iter().enumerate() {
                            if i > 0 {
                                self.out.push_str(", ");
                            }
                            self.print_expr(a, false);
                        }
                        self.out.push(')');
                    }
                }
            }
            ExprKind::AddrOf(inner) => {
                self.out.push('&');
                // Parenthesize `&(&x)` so it isn't lexed as `&&`.
                let need_paren =
                    expr_prec(inner) < 8 || matches!(inner.kind, ExprKind::AddrOf(_));
                if need_paren {
                    self.out.push('(');
                    self.print_expr(inner, false);
                    self.out.push(')');
                } else {
                    self.print_expr(inner, no_brace);
                }
            }
            ExprKind::Deref(inner) => {
                self.out.push('*');
                if expr_prec(inner) < 8 {
                    self.out.push('(');
                    self.print_expr(inner, false);
                    self.out.push(')');
                } else {
                    self.print_expr(inner, no_brace);
                }
            }
            ExprKind::Unary { op, expr } => {
                let _ = write!(self.out, "{op}");
                let need_paren = expr_prec(expr) < 8
                    || (*op == UnOp::Neg && matches!(expr.kind, ExprKind::Unary { op: UnOp::Neg, .. }));
                if need_paren {
                    self.out.push('(');
                    self.print_expr(expr, false);
                    self.out.push(')');
                } else {
                    self.print_expr(expr, no_brace);
                }
            }
            ExprKind::Binary { op, left, right } => {
                let p = binop_prec(*op);
                let l_coal = matches!(left.kind, ExprKind::Binary { op: BinOp::Coalesce, .. });
                let l_need = expr_prec(left) < p
                    || (expr_prec(left) == p && (is_right_assoc(*op) || is_non_assoc(*op)))
                    || (l_coal && is_coalesce_incompatible(*op));
                if l_need {
                    self.out.push('(');
                    self.print_expr(left, false);
                    self.out.push(')');
                } else {
                    self.print_expr(left, no_brace);
                }
                let _ = write!(self.out, " {op} ");
                let r_coal = matches!(right.kind, ExprKind::Binary { op: BinOp::Coalesce, .. });
                let r_need = expr_prec(right) < p
                    || (expr_prec(right) == p && (!is_right_assoc(*op) || is_non_assoc(*op)))
                    || (r_coal && is_coalesce_incompatible(*op));
                if r_need {
                    self.out.push('(');
                    self.print_expr(right, false);
                    self.out.push(')');
                } else {
                    self.print_expr(right, no_brace);
                }
            }
            ExprKind::ScriptLambda {
                params,
                ret_type,
                body,
            } => {
                if no_brace {
                    self.out.push('(');
                }
                self.out.push_str("fn(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_pattern(&p.pattern);
                    if let Some(t) = &p.ty {
                        self.out.push_str(": ");
                        self.print_type_expr(t);
                    }
                }
                self.out.push(')');
                if let Some(rt) = ret_type {
                    self.out.push_str(" -> ");
                    self.print_type_expr(rt);
                    self.out.push(' ');
                    if let ExprKind::Block(b) = &body.kind {
                        self.print_block(b);
                    } else {
                        self.print_expr(body, false);
                    }
                } else if let ExprKind::Block(b) = &body.kind {
                    self.out.push(' ');
                    self.print_block(b);
                } else {
                    self.out.push_str(" -> ");
                    // Parenthesize bodies that could otherwise be parsed as `-> type_expr { ... }`.
                    let need_paren = matches!(
                        body.kind,
                        ExprKind::ScriptLambda { .. }
                            | ExprKind::QueryCallback(_)
                            | ExprKind::StructLit { .. }
                    );
                    if need_paren {
                        self.out.push('(');
                    }
                    self.print_expr(body, false);
                    if need_paren {
                        self.out.push(')');
                    }
                }
                if no_brace {
                    self.out.push(')');
                }
            }
            ExprKind::QueryCallback(cb) => {
                if no_brace {
                    self.out.push('(');
                }
                self.print_query_callback(cb);
                if no_brace {
                    self.out.push(')');
                }
            }
            ExprKind::Block(block) => self.print_block(block),
            ExprKind::If {
                cond,
                then_block,
                else_expr,
            } => {
                self.out.push_str("if ");
                self.print_expr(cond, true);
                self.out.push(' ');
                self.print_block(then_block);
                self.print_else(else_expr);
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_expr,
            } => {
                self.out.push_str("if let ");
                self.print_pattern(pattern);
                self.out.push_str(" = ");
                self.print_expr(value, true);
                self.out.push(' ');
                self.print_block(then_block);
                self.print_else(else_expr);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.out.push_str("match ");
                self.print_expr(scrutinee, true);
                self.out.push_str(" {\n");
                self.indent += 1;
                for arm in arms {
                    self.write_indent();
                    self.print_pattern(&arm.pattern);
                    if let Some(g) = &arm.guard {
                        self.out.push_str(" if ");
                        self.print_expr(g, false);
                    }
                    self.out.push_str(" => ");
                    self.print_expr(&arm.body, false);
                    self.out.push_str(",\n");
                }
                self.indent -= 1;
                self.write_indent();
                self.out.push('}');
            }
            ExprKind::While { cond, body } => {
                self.out.push_str("while ");
                self.print_expr(cond, true);
                self.out.push(' ');
                self.print_block(body);
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => {
                self.out.push_str("for ");
                self.print_pattern(pattern);
                self.out.push_str(" in ");
                self.print_expr(iter, true);
                self.out.push(' ');
                self.print_block(body);
            }
        }
    }

    fn print_else(&mut self, else_expr: &Option<Box<Expr>>) {
        if let Some(e) = else_expr {
            self.out.push_str(" else ");
            self.print_expr(e, false);
        }
    }

    fn print_postfix_base(&mut self, base: &Expr, no_brace: bool, is_dot: bool) {
        let need_paren = expr_prec(base) < 9
            || (is_dot && matches!(base.kind, ExprKind::Literal(Literal::Int(_))));
        if need_paren {
            self.out.push('(');
            self.print_expr(base, false);
            self.out.push(')');
        } else {
            self.print_expr(base, no_brace);
        }
    }

    fn print_sort_keys(&mut self, keys: &[SortKey]) {
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.out.push(':');
            self.write_ident(k.node());
            self.out.push(' ');
            self.out.push_str(match k.dir {
                SortDir::Asc => "asc",
                SortDir::Desc => "desc",
            });
            self.out.push(' ');
            self.out.push_str(match k.unknowns {
                UnknownsOrder::First => "unknowns_first",
                UnknownsOrder::Last => "unknowns_last",
            });
        }
    }

    fn print_window_bound(&mut self, bound: rpcql_core::WindowFrameBound) {
        use std::fmt::Write;
        match bound {
            rpcql_core::WindowFrameBound::UnboundedPreceding
            | rpcql_core::WindowFrameBound::UnboundedFollowing => {}
            rpcql_core::WindowFrameBound::CurrentRow => self.out.push('@'),
            rpcql_core::WindowFrameBound::Preceding(0)
            | rpcql_core::WindowFrameBound::Following(0) => self.out.push('@'),
            rpcql_core::WindowFrameBound::Preceding(n) => {
                let _ = write!(self.out, "@-{n}");
            }
            rpcql_core::WindowFrameBound::Following(n) => {
                let _ = write!(self.out, "@+{n}");
            }
        }
    }

    fn print_seed_table_block(&mut self, tbl: &SeedTableBlock) {
        self.write_ident(&tbl.table.node);
        self.out.push_str(" { ");
        for (i, row) in tbl.rows.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            self.out.push_str("{ ");
            for (j, f) in row.node.iter().enumerate() {
                if j > 0 {
                    self.out.push_str(", ");
                }
                self.write_ident(&f.name.node);
                if let Some(v) = &f.value {
                    self.out.push_str(": ");
                    self.print_expr(v, false);
                }
            }
            self.out.push_str(" }");
        }
        self.out.push_str(" }");
    }

    fn print_record_lit_items(&mut self, items: &[RecordLitItem]) {
        self.out.push('{');
        for (i, it) in items.iter().enumerate() {
            if i > 0 {
                self.out.push_str(", ");
            }
            match it {
                RecordLitItem::Assign { name, value } => {
                    self.write_ident(&name.node);
                    self.out.push_str(": ");
                    self.print_qexpr(value, false);
                }
                RecordLitItem::Shorthand { base, field } => {
                    self.write_ident(&base.node);
                    self.out.push('.');
                    self.write_ident(&field.node);
                }
                RecordLitItem::BareShorthand(ident) => {
                    self.write_ident(&ident.node);
                }
            }
        }
        self.out.push('}');
    }

    fn print_query_callback(&mut self, cb: &QueryCallback) {
        self.out.push('\\');
        self.print_pattern(&cb.pattern);
        if let Some(ty) = &cb.ty {
            self.out.push_str(": ");
            self.print_type_expr(ty);
        }
        self.out.push_str(" -> ");
        self.print_qexpr(&cb.body, false);
    }

    fn print_qexpr(&mut self, expr: &QExpr, no_brace: bool) {
        match &expr.kind {
            QExprKind::Literal(lit) => self.print_literal(lit),
            QExprKind::Ident(ident) => self.write_ident(&ident.node),
            QExprKind::Call { name, args } => {
                self.write_ident(&name.node);
                self.out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_qexpr(a, false);
                }
                self.out.push(')');
            }
            QExprKind::RecordLit(items) => {
                self.print_record_lit_items(items);
            }
            QExprKind::RecordUpdate { base, clauses } => {
                if no_brace {
                    self.out.push('(');
                }
                self.print_q_postfix_base(base, no_brace, false);
                self.out.push_str(" {");
                for (i, c) in clauses.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(", ");
                    }
                    match c {
                        RecordUpdateClause::Assign { name, value } => {
                            self.write_ident(&name.node);
                            self.out.push_str(": ");
                            self.print_qexpr(value, false);
                        }
                        RecordUpdateClause::Shorthand { base, field } => {
                            self.write_ident(&base.node);
                            self.out.push('.');
                            self.write_ident(&field.node);
                        }
                        RecordUpdateClause::Remove(name) => {
                            self.out.push('-');
                            self.write_ident(&name.node);
                        }
                        RecordUpdateClause::Rename { from, to } => {
                            self.write_ident(&from.node);
                            self.out.push_str(" => ");
                            self.write_ident(&to.node);
                        }
                    }
                }
                self.out.push('}');
                if no_brace {
                    self.out.push(')');
                }
            }
            QExprKind::FieldAccess { base, field } => {
                self.print_q_postfix_base(base, no_brace, true);
                self.out.push('.');
                self.write_ident(&field.node);
            }
            QExprKind::TupleAccess { base, index, .. } => {
                self.print_q_postfix_base(base, no_brace, true);
                let _ = write!(self.out, ".{index}");
            }
            QExprKind::Ascribe { expr, ty } => {
                self.out.push('(');
                self.print_qexpr(expr, false);
                self.out.push_str(" : ");
                self.print_type_expr(ty);
                self.out.push(')');
            }
            QExprKind::Deref(inner) => {
                self.out.push('*');
                if qexpr_prec(inner) < 8 {
                    self.out.push('(');
                    self.print_qexpr(inner, false);
                    self.out.push(')');
                } else {
                    self.print_qexpr(inner, no_brace);
                }
            }
            QExprKind::Unary { op, expr } => {
                let _ = write!(self.out, "{op}");
                let need_paren = qexpr_prec(expr) < 8
                    || (*op == UnOp::Neg
                        && matches!(expr.kind, QExprKind::Unary { op: UnOp::Neg, .. }));
                if need_paren {
                    self.out.push('(');
                    self.print_qexpr(expr, false);
                    self.out.push(')');
                } else {
                    self.print_qexpr(expr, no_brace);
                }
            }
            QExprKind::Binary { op, left, right } => {
                let p = binop_prec(*op);
                let l_coal = matches!(left.kind, QExprKind::Binary { op: BinOp::Coalesce, .. });
                let l_need = qexpr_prec(left) < p
                    || (qexpr_prec(left) == p && (is_right_assoc(*op) || is_non_assoc(*op)))
                    || (l_coal && is_coalesce_incompatible(*op));
                if l_need {
                    self.out.push('(');
                    self.print_qexpr(left, false);
                    self.out.push(')');
                } else {
                    self.print_qexpr(left, no_brace);
                }
                let _ = write!(self.out, " {op} ");
                let r_coal = matches!(right.kind, QExprKind::Binary { op: BinOp::Coalesce, .. });
                let r_need = qexpr_prec(right) < p
                    || (qexpr_prec(right) == p && (!is_right_assoc(*op) || is_non_assoc(*op)))
                    || (r_coal && is_coalesce_incompatible(*op));
                if r_need {
                    self.out.push('(');
                    self.print_qexpr(right, false);
                    self.out.push(')');
                } else {
                    self.print_qexpr(right, no_brace);
                }
            }
            QExprKind::In { expr, rhs } => {
                let need_paren = qexpr_prec(expr) <= binop_prec(BinOp::In)
                    || matches!(expr.kind, QExprKind::Binary { op: BinOp::Coalesce, .. });
                if need_paren {
                    self.out.push('(');
                    self.print_qexpr(expr, false);
                    self.out.push(')');
                } else {
                    self.print_qexpr(expr, no_brace);
                }
                self.out.push_str(" in ");
                match rhs {
                    QInRhs::List(items) => {
                        self.out.push('[');
                        for (i, it) in items.iter().enumerate() {
                            if i > 0 {
                                self.out.push_str(", ");
                            }
                            self.print_qexpr(it, false);
                        }
                        self.out.push(']');
                    }
                    QInRhs::Path { base, steps } => {
                        let trailing_derefs = steps
                            .iter()
                            .rev()
                            .take_while(|s| matches!(s, QPathStep::Deref))
                            .count();
                        for _ in 0..trailing_derefs {
                            self.out.push('*');
                        }
                        self.write_ident(&base.node);
                        for s in &steps[..steps.len() - trailing_derefs] {
                            match s {
                                QPathStep::Field(f) => {
                                    self.out.push('.');
                                    self.write_ident(&f.node);
                                }
                                QPathStep::TupleIndex(idx, _) => {
                                    let _ = write!(self.out, ".{idx}");
                                }
                                QPathStep::Deref => {}
                            }
                        }
                    }
                }
            }
            QExprKind::If {
                cond,
                then_expr,
                else_expr,
            } => {
                self.out.push_str("if ");
                self.print_qexpr(cond, true);
                self.out.push_str(" { ");
                self.print_qexpr(then_expr, false);
                self.out.push_str(" } else ");
                if matches!(else_expr.kind, QExprKind::If { .. }) {
                    self.print_qexpr(else_expr, false);
                } else {
                    self.out.push_str("{ ");
                    self.print_qexpr(else_expr, false);
                    self.out.push_str(" }");
                }
            }
        }
    }

    fn print_q_postfix_base(&mut self, base: &QExpr, no_brace: bool, is_dot: bool) {
        let need_paren = qexpr_prec(base) < 9
            || (is_dot && matches!(base.kind, QExprKind::Literal(Literal::Int(_))));
        if need_paren {
            self.out.push('(');
            self.print_qexpr(base, false);
            self.out.push(')');
        } else {
            self.print_qexpr(base, no_brace);
        }
    }
}

trait SortKeyExt {
    fn node(&self) -> &str;
}

impl SortKeyExt for SortKey {
    fn node(&self) -> &str {
        &self.field.node
    }
}

fn binop_prec(op: BinOp) -> u8 {
    match op {
        BinOp::Or => 2,
        BinOp::And => 3,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::In => 4,
        BinOp::Coalesce => 5,
        BinOp::Add | BinOp::Sub => 6,
        BinOp::Mul | BinOp::Div | BinOp::Mod => 7,
    }
}

fn is_coalesce_incompatible(op: BinOp) -> bool {
    matches!(op, BinOp::Or | BinOp::And | BinOp::In) || op.is_comparison()
}

fn is_right_assoc(op: BinOp) -> bool {
    matches!(op, BinOp::Coalesce)
}

fn is_non_assoc(op: BinOp) -> bool {
    op.is_comparison() || op == BinOp::In
}

fn expr_prec(expr: &Expr) -> u8 {
    match &expr.kind {
        ExprKind::Block(_)
        | ExprKind::RecordLit(_)
        | ExprKind::If { .. }
        | ExprKind::IfLet { .. }
        | ExprKind::Match { .. }
        | ExprKind::While { .. }
        | ExprKind::For { .. } => 0,
        ExprKind::ScriptLambda { .. } | ExprKind::QueryCallback(_) => 1,
        ExprKind::Binary { op, .. } => binop_prec(*op),
        ExprKind::Unary { .. } | ExprKind::AddrOf(_) | ExprKind::Deref(_) => 8,
        _ => 9,
    }
}

fn qexpr_prec(expr: &QExpr) -> u8 {
    match &expr.kind {
        QExprKind::If { .. } => 0,
        QExprKind::Binary { op, .. } => binop_prec(*op),
        QExprKind::In { .. } => binop_prec(BinOp::In),
        QExprKind::Unary { .. } | QExprKind::Deref(_) => 8,
        _ => 9,
    }
}

// ---- Span stripping ----

fn z() -> Span {
    Span::default()
}

fn zero_ident(id: &mut Ident) {
    id.span = z();
}

fn zero_path(p: &mut TypePath) {
    for seg in &mut p.segments {
        zero_ident(seg);
    }
}

fn zero_lit(lit: &mut Literal) {
    if let Literal::Float(v) = lit {
        if *v == 0.0 {
            *v = 0.0;
        }
    }
}

fn zero_program(p: &mut Program) {
    for item in &mut p.items {
        match item {
            Item::Import(imp) => zero_import(imp),
            Item::TypeAlias(ta) => {
                zero_ident(&mut ta.name);
                ta.type_params.iter_mut().for_each(zero_ident);
                zero_type(&mut ta.ty);
                ta.span = z();
            }
            Item::Struct(sd) => {
                zero_ident(&mut sd.name);
                sd.type_params.iter_mut().for_each(zero_ident);
                for f in &mut sd.fields {
                    zero_ident(&mut f.name);
                    zero_type(&mut f.ty);
                    f.span = z();
                }
                sd.span = z();
            }
            Item::Enum(ed) => {
                zero_ident(&mut ed.name);
                ed.type_params.iter_mut().for_each(zero_ident);
                for v in &mut ed.variants {
                    zero_ident(&mut v.name);
                    match &mut v.kind {
                        EnumVariantKind::Unit => {}
                        EnumVariantKind::Tuple(ts) => ts.iter_mut().for_each(zero_type),
                        EnumVariantKind::Struct(fs) => {
                            for f in fs {
                                zero_ident(&mut f.name);
                                zero_type(&mut f.ty);
                                f.span = z();
                            }
                        }
                    }
                    v.span = z();
                }
                ed.span = z();
            }
            Item::Fn(fd) => {
                zero_ident(&mut fd.name);
                fd.type_params.iter_mut().for_each(zero_ident);
                for pm in &mut fd.params {
                    zero_pat(&mut pm.pattern);
                    zero_type(&mut pm.ty);
                    pm.span = z();
                }
                if let Some(rt) = &mut fd.ret_type {
                    zero_type(rt);
                }
                zero_block(&mut fd.body);
                fd.span = z();
            }
            Item::Query(qd) => {
                zero_ident(&mut qd.name);
                qd.type_params.iter_mut().for_each(zero_ident);
                for pm in &mut qd.params {
                    zero_pat(&mut pm.pattern);
                    zero_type(&mut pm.ty);
                    pm.span = z();
                }
                if let Some(rt) = &mut qd.ret_type {
                    zero_type(rt);
                }
                zero_block(&mut qd.body);
                qd.span = z();
            }
            Item::Modify(md) => {
                zero_ident(&mut md.name);
                md.type_params.iter_mut().for_each(zero_ident);
                for pm in &mut md.params {
                    zero_pat(&mut pm.pattern);
                    zero_type(&mut pm.ty);
                    pm.span = z();
                }
                if let Some(rt) = &mut md.ret_type {
                    zero_type(rt);
                }
                zero_block(&mut md.body);
                md.span = z();
            }
            Item::Suite(sd) => {
                zero_ident(&mut sd.name);
                for item in &mut sd.items {
                    match item {
                        SuiteItem::ImportDb { path, alias, span } => {
                            zero_path(path);
                            if let Some(a) = alias {
                                zero_ident(a);
                            }
                            *span = z();
                        }
                        SuiteItem::Db(db) => {
                            zero_ident(&mut db.name);
                            if let Some(p) = &mut db.parent {
                                zero_path(p);
                            }
                            for tbl in &mut db.tables {
                                zero_seed_table_block(tbl);
                            }
                            db.span = z();
                        }
                        SuiteItem::Test(t) => {
                            zero_ident(&mut t.name);
                            for pm in &mut t.params {
                                zero_pat(&mut pm.pattern);
                                zero_type(&mut pm.ty);
                                pm.span = z();
                            }
                            if let Some(u) = &mut t.using_db {
                                zero_path(u);
                            }
                            zero_block(&mut t.body);
                            if let Some(cases) = &mut t.cases {
                                cases.span = z();
                                for c in &mut cases.node {
                                    c.label.span = z();
                                    zero_expr(&mut c.value);
                                    c.span = z();
                                }
                            }
                            t.span = z();
                        }
                    }
                }
                sd.span = z();
            }
        }
    }
}

fn zero_seed_table_block(tbl: &mut SeedTableBlock) {
    zero_ident(&mut tbl.table);
    for row in &mut tbl.rows {
        row.span = z();
        for f in &mut row.node {
            zero_ident(&mut f.name);
            if let Some(v) = &mut f.value {
                zero_expr(v);
            }
            f.span = z();
        }
    }
    tbl.span = z();
}

fn zero_import(imp: &mut ImportDecl) {
    match imp {
        ImportDecl::Table { name, span } => {
            zero_ident(name);
            *span = z();
        }
        ImportDecl::ModuleOrSymbol { path, alias, span } => {
            zero_path(path);
            if let Some(a) = alias {
                zero_ident(a);
            }
            *span = z();
        }
    }
}

fn zero_type(t: &mut TypeExpr) {
    t.span = z();
    match &mut t.kind {
        TypeExprKind::Named { path, args } => {
            zero_path(path);
            args.iter_mut().for_each(zero_type);
        }
        TypeExprKind::Typeof(e) | TypeExprKind::Rowof(e) => zero_expr(e),
        TypeExprKind::Record(fs) => {
            for (n, ft) in fs {
                zero_ident(n);
                zero_type(ft);
            }
        }
        TypeExprKind::RecordUpdate { base, clauses } => {
            zero_type(base);
            for c in clauses {
                match c {
                    RecordTypeClause::Assign { name, ty } => {
                        zero_ident(name);
                        zero_type(ty);
                    }
                    RecordTypeClause::Remove(n) => zero_ident(n),
                    RecordTypeClause::Rename { from, to } => {
                        zero_ident(from);
                        zero_ident(to);
                    }
                }
            }
        }
        TypeExprKind::Tuple(ts) => ts.iter_mut().for_each(zero_type),
        TypeExprKind::Unit => {}
        TypeExprKind::Rel(i) | TypeExprKind::Mod(i) | TypeExprKind::Ptr(i) => zero_type(i),
        TypeExprKind::Fn { params, ret } => {
            params.iter_mut().for_each(zero_type);
            zero_type(ret);
        }
        TypeExprKind::Callback { param, ret } => {
            zero_type(param);
            zero_type(ret);
        }
    }
}

fn zero_pat(p: &mut Pattern) {
    p.span = z();
    match &mut p.kind {
        PatternKind::Wildcard => {}
        PatternKind::Binding(i) => zero_ident(i),
        PatternKind::Literal(l) => zero_lit(l),
        PatternKind::Tuple(es) | PatternKind::Or(es) => es.iter_mut().for_each(zero_pat),
        PatternKind::StructOrVariant { path, fields, .. } => {
            zero_path(path);
            for f in fields {
                zero_ident(&mut f.name);
                if let Some(sub) = &mut f.pattern {
                    zero_pat(sub);
                }
                f.span = z();
            }
        }
        PatternKind::TupleVariant { path, elems } => {
            zero_path(path);
            elems.iter_mut().for_each(zero_pat);
        }
        PatternKind::UnitVariant(path) => zero_path(path),
    }
}

fn zero_block(b: &mut Block) {
    b.span = z();
    for s in &mut b.stmts {
        match s {
            Stmt::Empty(sp) | Stmt::Break(sp) | Stmt::Continue(sp) => *sp = z(),
            Stmt::Import(imp) => zero_import(imp),
            Stmt::Seed(seed) => zero_seed_table_block(seed),
            Stmt::Let {
                pattern,
                ty,
                value,
                span,
                ..
            } => {
                zero_pat(pattern);
                if let Some(t) = ty {
                    zero_type(t);
                }
                zero_expr(value);
                *span = z();
            }
            Stmt::LetElse {
                pattern,
                ty,
                value,
                else_block,
                span,
            } => {
                zero_pat(pattern);
                if let Some(t) = ty {
                    zero_type(t);
                }
                zero_expr(value);
                zero_block(else_block);
                *span = z();
            }
            Stmt::Assign {
                target,
                value,
                span,
            } => {
                zero_lvalue(target);
                zero_expr(value);
                *span = z();
            }
            Stmt::Return { value, span } => {
                if let Some(v) = value {
                    zero_expr(v);
                }
                *span = z();
            }
            Stmt::Expr { expr, span, .. } => {
                zero_expr(expr);
                *span = z();
            }
        }
    }
    if let Some(t) = &mut b.tail {
        zero_expr(t);
    }
}

fn zero_lvalue(lv: &mut LValue) {
    match lv {
        LValue::Local(i) => zero_ident(i),
        LValue::Deref(b) => zero_lvalue(b),
        LValue::Field { base, field } => {
            zero_lvalue(base);
            zero_ident(field);
        }
    }
}

fn zero_expr(e: &mut Expr) {
    e.span = z();
    match &mut e.kind {
        ExprKind::Literal(l) => zero_lit(l),
        ExprKind::Path(p) => zero_path(p),
        ExprKind::ModNoop => {}
        ExprKind::RecordLit(fields) => {
            for f in fields {
                zero_ident(&mut f.name);
                if let Some(v) = &mut f.value {
                    zero_expr(v);
                }
                f.span = z();
            }
        }
        ExprKind::StructLit { path, fields } => {
            zero_path(path);
            for f in fields {
                zero_ident(&mut f.name);
                if let Some(v) = &mut f.value {
                    zero_expr(v);
                }
                f.span = z();
            }
        }
        ExprKind::ListLit(es) | ExprKind::TupleLit(es) => es.iter_mut().for_each(zero_expr),
        ExprKind::Ascribe { expr, ty } => {
            zero_expr(expr);
            zero_type(ty);
        }
        ExprKind::FieldAccess { base, field } => {
            zero_expr(base);
            zero_ident(field);
        }
        ExprKind::TupleAccess {
            base, index_span, ..
        } => {
            zero_expr(base);
            *index_span = z();
        }
        ExprKind::Call { callee, args } => {
            zero_expr(callee);
            args.iter_mut().for_each(zero_expr);
        }
        ExprKind::RelOp { base, op } => {
            zero_expr(base);
            match op {
                RelOpCall::GroupBy { keys, proj, span } => {
                    keys.iter_mut().for_each(zero_ident);
                    zero_cb(proj);
                    *span = z();
                }
                RelOpCall::Aggregate { proj, span } => {
                    zero_cb(proj);
                    *span = z();
                }
                RelOpCall::Window {
                    partition_by,
                    order_by,
                    frame,
                    proj,
                    span,
                } => {
                    partition_by.iter_mut().for_each(zero_ident);
                    for k in order_by {
                        zero_ident(&mut k.field);
                        k.span = z();
                    }
                    if let Some(f) = frame {
                        f.span = z();
                    }
                    zero_cb(proj);
                    *span = z();
                }
                RelOpCall::Sort { keys, span } => {
                    for k in keys {
                        zero_ident(&mut k.field);
                        k.span = z();
                    }
                    *span = z();
                }
                RelOpCall::Insert { source, span } => {
                    match source {
                        InsertSource::Record { items, span: rspan } => {
                            for item in items {
                                match item {
                                    RecordLitItem::Assign { name, value } => {
                                        zero_ident(name);
                                        zero_qexpr(value);
                                    }
                                    RecordLitItem::Shorthand { base, field } => {
                                        zero_ident(base);
                                        zero_ident(field);
                                    }
                                    RecordLitItem::BareShorthand(ident) => {
                                        zero_ident(ident);
                                    }
                                }
                            }
                            *rspan = z();
                        }
                        InsertSource::Expr(expr) => zero_expr(expr),
                    }
                    *span = z();
                }
                RelOpCall::OnConflict {
                    target,
                    updater,
                    span,
                } => {
                    target.iter_mut().for_each(zero_ident);
                    if let Some(upd) = updater {
                        zero_expr(upd);
                    }
                    *span = z();
                }
                RelOpCall::Named { name, args, span } => {
                    zero_ident(name);
                    args.iter_mut().for_each(zero_expr);
                    *span = z();
                }
            }
        }
        ExprKind::Unary { expr, .. } | ExprKind::AddrOf(expr) | ExprKind::Deref(expr) => {
            zero_expr(expr);
        }
        ExprKind::Binary { left, right, .. } => {
            zero_expr(left);
            zero_expr(right);
        }
        ExprKind::ScriptLambda {
            params,
            ret_type,
            body,
        } => {
            for p in params {
                zero_pat(&mut p.pattern);
                if let Some(t) = &mut p.ty {
                    zero_type(t);
                }
                p.span = z();
            }
            if let Some(rt) = ret_type {
                zero_type(rt);
            }
            zero_expr(body);
        }
        ExprKind::QueryCallback(cb) => zero_cb(cb),
        ExprKind::Block(b) => zero_block(b),
        ExprKind::If {
            cond,
            then_block,
            else_expr,
        } => {
            zero_expr(cond);
            zero_block(then_block);
            if let Some(el) = else_expr {
                zero_expr(el);
            }
        }
        ExprKind::IfLet {
            pattern,
            value,
            then_block,
            else_expr,
        } => {
            zero_pat(pattern);
            zero_expr(value);
            zero_block(then_block);
            if let Some(el) = else_expr {
                zero_expr(el);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            zero_expr(scrutinee);
            for a in arms {
                zero_pat(&mut a.pattern);
                if let Some(g) = &mut a.guard {
                    zero_expr(g);
                }
                zero_expr(&mut a.body);
                a.span = z();
            }
        }
        ExprKind::While { cond, body } => {
            zero_expr(cond);
            zero_block(body);
        }
        ExprKind::For {
            pattern,
            iter,
            body,
        } => {
            zero_pat(pattern);
            zero_expr(iter);
            zero_block(body);
        }
    }
}

fn zero_cb(cb: &mut QueryCallback) {
    zero_pat(&mut cb.pattern);
    if let Some(t) = &mut cb.ty {
        zero_type(t);
    }
    zero_qexpr(&mut cb.body);
    cb.span = z();
}

fn zero_qexpr(e: &mut QExpr) {
    e.span = z();
    match &mut e.kind {
        QExprKind::Literal(l) => zero_lit(l),
        QExprKind::Ident(i) => zero_ident(i),
        QExprKind::Call { name, args } => {
            zero_ident(name);
            args.iter_mut().for_each(zero_qexpr);
        }
        QExprKind::RecordLit(items) => {
            for it in items {
                match it {
                    RecordLitItem::Assign { name, value } => {
                        zero_ident(name);
                        zero_qexpr(value);
                    }
                    RecordLitItem::Shorthand { base, field } => {
                        zero_ident(base);
                        zero_ident(field);
                    }
                    RecordLitItem::BareShorthand(ident) => {
                        zero_ident(ident);
                    }
                }
            }
        }
        QExprKind::RecordUpdate { base, clauses } => {
            zero_qexpr(base);
            for c in clauses {
                match c {
                    RecordUpdateClause::Assign { name, value } => {
                        zero_ident(name);
                        zero_qexpr(value);
                    }
                    RecordUpdateClause::Shorthand { base, field } => {
                        zero_ident(base);
                        zero_ident(field);
                    }
                    RecordUpdateClause::Remove(n) => zero_ident(n),
                    RecordUpdateClause::Rename { from, to } => {
                        zero_ident(from);
                        zero_ident(to);
                    }
                }
            }
        }
        QExprKind::FieldAccess { base, field } => {
            zero_qexpr(base);
            zero_ident(field);
        }
        QExprKind::TupleAccess {
            base, index_span, ..
        } => {
            zero_qexpr(base);
            *index_span = z();
        }
        QExprKind::Ascribe { expr, ty } => {
            zero_qexpr(expr);
            zero_type(ty);
        }
        QExprKind::Unary { expr, .. } | QExprKind::Deref(expr) => zero_qexpr(expr),
        QExprKind::Binary { left, right, .. } => {
            zero_qexpr(left);
            zero_qexpr(right);
        }
        QExprKind::In { expr, rhs } => {
            zero_qexpr(expr);
            match rhs {
                QInRhs::List(es) => es.iter_mut().for_each(zero_qexpr),
                QInRhs::Path { base, steps } => {
                    zero_ident(base);
                    for s in steps {
                        match s {
                            QPathStep::Field(f) => zero_ident(f),
                            QPathStep::TupleIndex(_, sp) => *sp = z(),
                            QPathStep::Deref => {}
                        }
                    }
                }
            }
        }
        QExprKind::If {
            cond,
            then_expr,
            else_expr,
        } => {
            zero_qexpr(cond);
            zero_qexpr(then_expr);
            zero_qexpr(else_expr);
        }
    }
}

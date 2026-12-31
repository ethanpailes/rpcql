use rpcql_core::{BinOp, Literal, SortDir, Span, Spanned, UnOp, UnknownsOrder};

pub type Ident = Spanned<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePath {
    pub segments: Vec<Ident>,
}

impl TypePath {
    pub fn single(ident: Ident) -> Self {
        Self {
            segments: vec![ident],
        }
    }

    pub fn is_single(&self) -> bool {
        self.segments.len() == 1
    }

    pub fn as_single(&self) -> Option<&Ident> {
        if self.segments.len() == 1 {
            self.segments.first()
        } else {
            None
        }
    }

    pub fn first(&self) -> &Ident {
        &self.segments[0]
    }

    pub fn last(&self) -> &Ident {
        self.segments.last().expect("TypePath is never empty")
    }

    pub fn span(&self) -> Span {
        let first = self.segments.first().expect("TypePath is never empty").span;
        let last = self.segments.last().expect("TypePath is never empty").span;
        first.merge(last)
    }

    pub fn display(&self) -> String {
        self.segments
            .iter()
            .map(|s| s.node.as_str())
            .collect::<Vec<_>>()
            .join("::")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Import(ImportDecl),
    TypeAlias(TypeAliasDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Fn(FnDecl),
    Query(QueryDecl),
    Modify(ModifyDecl),
    Suite(SuiteDecl),
}

impl Item {
    pub fn span(&self) -> Span {
        match self {
            Item::Import(imp) => imp.span(),
            Item::TypeAlias(ta) => ta.span,
            Item::Struct(sd) => sd.span,
            Item::Enum(ed) => ed.span,
            Item::Fn(fd) => fd.span,
            Item::Query(qd) => qd.span,
            Item::Modify(md) => md.span,
            Item::Suite(sd) => sd.span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SuiteDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub items: Vec<SuiteItem>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SuiteItem {
    ImportDb {
        path: TypePath,
        alias: Option<Ident>,
        span: Span,
    },
    Db(TestDbDecl),
    Test(TestDecl),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeedTableBlock {
    pub table: Ident,
    pub rows: Vec<Spanned<Vec<(Ident, Expr)>>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TestDbDecl {
    pub name: Ident,
    pub parent: Option<TypePath>,
    pub tables: Vec<SeedTableBlock>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TestParamCase {
    pub label: Spanned<String>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TestDecl {
    pub name: Ident,
    pub params: Vec<Param>,
    pub using_db: Option<TypePath>,
    pub body: Block,
    pub cases: Option<Spanned<Vec<TestParamCase>>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportDecl {
    Table {
        name: Ident,
        span: Span,
    },
    SchemaWildcard {
        span: Span,
    },
    ModuleOrSymbol {
        path: TypePath,
        alias: Option<Ident>,
        span: Span,
    },
}

impl ImportDecl {
    pub fn span(&self) -> Span {
        match self {
            ImportDecl::Table { span, .. }
            | ImportDecl::SchemaWildcard { span }
            | ImportDecl::ModuleOrSymbol { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeAliasDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructField {
    pub doc: Option<String>,
    pub name: Ident,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub fields: Vec<StructField>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnumVariantKind {
    Unit,
    Tuple(Vec<TypeExpr>),
    Struct(Vec<StructField>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnumVariant {
    pub doc: Option<String>,
    pub name: Ident,
    pub kind: EnumVariantKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnumDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub variants: Vec<EnumVariant>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub pattern: Pattern,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FnDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub params: Vec<Param>,
    pub ret_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub params: Vec<Param>,
    pub ret_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModifyDecl {
    pub doc: Option<String>,
    pub name: Ident,
    pub type_params: Vec<Ident>,
    pub params: Vec<Param>,
    pub ret_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeExpr {
    pub kind: TypeExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeExprKind {
    Named {
        path: TypePath,
        args: Vec<TypeExpr>,
    },
    Typeof(Box<Expr>),
    Record(Vec<(Ident, TypeExpr)>),
    RecordUpdate {
        base: Box<TypeExpr>,
        clauses: Vec<RecordTypeClause>,
    },
    Tuple(Vec<TypeExpr>),
    Unit,
    Rel(Box<TypeExpr>),
    Mod(Box<TypeExpr>),
    Ptr(Box<TypeExpr>),
    Fn {
        params: Vec<TypeExpr>,
        ret: Box<TypeExpr>,
    },
    Callback {
        param: Box<TypeExpr>,
        ret: Box<TypeExpr>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RecordTypeClause {
    Assign { name: Ident, ty: TypeExpr },
    Remove(Ident),
    Rename { from: Ident, to: Ident },
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructPatternField {
    pub name: Ident,
    pub pattern: Option<Pattern>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PatternKind {
    Wildcard,
    Binding(Ident),
    Literal(Literal),
    Tuple(Vec<Pattern>),
    StructOrVariant {
        path: TypePath,
        fields: Vec<StructPatternField>,
        rest: bool,
    },
    TupleVariant {
        path: TypePath,
        elems: Vec<Pattern>,
    },
    UnitVariant(TypePath),
    Or(Vec<Pattern>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LValue {
    Local(Ident),
    Deref(Box<LValue>),
    Field { base: Box<LValue>, field: Ident },
}

impl LValue {
    pub fn span(&self) -> Span {
        match self {
            LValue::Local(i) => i.span,
            LValue::Deref(b) => b.span(),
            LValue::Field { base, field } => base.span().merge(field.span),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Empty(Span),
    Import(ImportDecl),
    Seed(SeedTableBlock),
    Let {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
        mutable: bool,
        span: Span,
    },
    LetElse {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
        else_block: Block,
        span: Span,
    },
    Assign {
        target: LValue,
        value: Expr,
        span: Span,
    },
    Return {
        value: Option<Expr>,
        span: Span,
    },
    Break(Span),
    Continue(Span),
    Expr {
        expr: Expr,
        has_semi: bool,
        span: Span,
    },
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Stmt::Empty(span)
            | Stmt::Break(span)
            | Stmt::Continue(span)
            | Stmt::Let { span, .. }
            | Stmt::LetElse { span, .. }
            | Stmt::Assign { span, .. }
            | Stmt::Return { span, .. }
            | Stmt::Expr { span, .. } => *span,
            Stmt::Import(imp) => imp.span(),
            Stmt::Seed(seed) => seed.span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParam {
    pub pattern: Pattern,
    pub ty: Option<TypeExpr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructLitField {
    pub name: Ident,
    pub value: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    pub fn is_block_like(&self) -> bool {
        matches!(
            self.kind,
            ExprKind::Block(_)
                | ExprKind::If { .. }
                | ExprKind::IfLet { .. }
                | ExprKind::Match { .. }
                | ExprKind::While { .. }
                | ExprKind::For { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    Literal(Literal),
    Path(TypePath),
    StructLit {
        path: TypePath,
        fields: Vec<StructLitField>,
    },
    RecordLit(Vec<(Ident, Expr)>),
    ListLit(Vec<Expr>),
    TupleLit(Vec<Expr>),
    Ascribe {
        expr: Box<Expr>,
        ty: TypeExpr,
    },
    FieldAccess {
        base: Box<Expr>,
        field: Ident,
    },
    TupleAccess {
        base: Box<Expr>,
        index: usize,
        index_span: Span,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    RelOp {
        base: Box<Expr>,
        op: RelOpCall,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    AddrOf(Box<Expr>),
    Deref(Box<Expr>),
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    ScriptLambda {
        params: Vec<LambdaParam>,
        ret_type: Option<TypeExpr>,
        body: Box<Expr>,
    },
    QueryCallback(QueryCallback),
    Block(Block),
    If {
        cond: Box<Expr>,
        then_block: Block,
        else_expr: Option<Box<Expr>>,
    },
    IfLet {
        pattern: Pattern,
        value: Box<Expr>,
        then_block: Block,
        else_expr: Option<Box<Expr>>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    While {
        cond: Box<Expr>,
        body: Block,
    },
    For {
        pattern: Pattern,
        iter: Box<Expr>,
        body: Block,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub field: Ident,
    pub dir: SortDir,
    pub unknowns: UnknownsOrder,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RelOpCall {
    GroupBy {
        keys: Vec<Ident>,
        proj: QueryCallback,
        span: Span,
    },
    Aggregate {
        proj: QueryCallback,
        span: Span,
    },
    Window {
        partition_by: Vec<Ident>,
        order_by: Vec<SortKey>,
        frame: Option<Spanned<rpcql_core::WindowFrame>>,
        proj: QueryCallback,
        span: Span,
    },
    Sort {
        keys: Vec<SortKey>,
        span: Span,
    },
    Insert {
        source: InsertSource,
        span: Span,
    },
    OnConflict {
        target: Vec<Ident>,
        updater: Option<Box<Expr>>,
        span: Span,
    },
    Named {
        name: Ident,
        args: Vec<Expr>,
        span: Span,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Record {
        items: Vec<RecordLitItem>,
        span: Span,
    },
    Expr(Box<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryCallback {
    pub pattern: Pattern,
    pub ty: Option<TypeExpr>,
    pub body: Box<QExpr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QExpr {
    pub kind: QExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QInRhs {
    List(Vec<QExpr>),
    Path {
        base: Ident,
        steps: Vec<QPathStep>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QPathStep {
    Field(Ident),
    TupleIndex(usize, Span),
    Deref,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QExprKind {
    Literal(Literal),
    Ident(Ident),
    Call {
        name: Ident,
        args: Vec<QExpr>,
    },
    RecordLit(Vec<RecordLitItem>),
    RecordUpdate {
        base: Box<QExpr>,
        clauses: Vec<RecordUpdateClause>,
    },
    FieldAccess {
        base: Box<QExpr>,
        field: Ident,
    },
    TupleAccess {
        base: Box<QExpr>,
        index: usize,
        index_span: Span,
    },
    Ascribe {
        expr: Box<QExpr>,
        ty: TypeExpr,
    },
    Unary {
        op: UnOp,
        expr: Box<QExpr>,
    },
    Deref(Box<QExpr>),
    Binary {
        op: BinOp,
        left: Box<QExpr>,
        right: Box<QExpr>,
    },
    In {
        expr: Box<QExpr>,
        rhs: QInRhs,
    },
    If {
        cond: Box<QExpr>,
        then_expr: Box<QExpr>,
        else_expr: Box<QExpr>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RecordLitItem {
    Assign { name: Ident, value: QExpr },
    Shorthand { base: Ident, field: Ident },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RecordUpdateClause {
    Assign { name: Ident, value: QExpr },
    Shorthand { base: Ident, field: Ident },
    Remove(Ident),
    Rename { from: Ident, to: Ident },
}

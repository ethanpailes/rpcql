use crate::ScalarType;
use crate::catalog::Catalog;
use crate::ops::{AggKind, BinOp, JoinKind, Literal, SetOpKind, SortDir, UnOp, UnknownsOrder};
use crate::types::{
    EnumDef, EnumId, FnId, LocalId, ModId, QueryId, RecordType, RelId, RowCardinality, RowId,
    StructDef, StructId, Type,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledModule {
    pub format_version: u32,
    pub dialect: String,
    /// Full schema catalog captured at compile time (for strict checks and mismatch diagnostics).
    pub schema: Catalog,
    /// Subset of `schema` (tables and columns) actually referenced by this module's queries.
    pub referenced_schema: Catalog,
    pub structs: Vec<StructDef>,
    pub enums: Vec<EnumDef>,
    pub functions: Vec<ScriptFn>,
    pub queries: Vec<ScriptQuery>,
    #[serde(default)]
    pub modifications: Vec<ScriptMod>,
}

impl CompiledModule {
    /// Returns a deterministic SHA-256 hex digest of this module's canonical JSON serialization.
    pub fn content_hash(&self) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(self)?;
        Ok(crate::hash::sha256_hex(&bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalDef {
    pub id: LocalId,
    pub name: String,
    pub ty: Type,
    pub mutable: bool,
    /// True if `&local` (or `&local.field`) was taken, requiring an arena cell for aliasing.
    #[serde(default)]
    pub escaped: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptFn {
    pub id: FnId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    pub name: String,
    pub doc: Option<String>,
    pub type_params: Vec<String>,
    pub param: PatternIr,
    pub param_type: Type,
    pub return_type: Type,
    pub body: BlockIr,
    pub locals: Vec<LocalDef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptQuery {
    pub id: QueryId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    /// Qualified runtime lookup key (`module::name` when `module` is non-empty, else `name`).
    pub name: String,
    pub doc: Option<String>,
    pub type_params: Vec<String>,
    /// Original named parameters (before single-parameter tuple desugaring) for RPC/codegen.
    pub named_params: Vec<(String, Type)>,
    pub param: PatternIr,
    pub param_type: Type,
    pub return_type: Type,
    pub body: BlockIr,
    pub locals: Vec<LocalDef>,
    /// True if the query body contains any `.lock_for_update` or `.lock_for_share` call.
    /// Used by PostgreSQL wrapper codegen to emit `VOLATILE` instead of `STABLE`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uses_row_locking: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptMod {
    pub id: ModId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module: Vec<String>,
    /// Qualified runtime lookup key (`module::name` when `module` is non-empty, else `name`).
    pub name: String,
    pub doc: Option<String>,
    pub type_params: Vec<String>,
    /// Original named parameters (before single-parameter tuple desugaring) for RPC/codegen.
    pub named_params: Vec<(String, Type)>,
    pub param: PatternIr,
    pub param_type: Type,
    /// `mod int`, `mod rel R`, `mod First<R>`, or `mod One<R>`.
    pub return_type: Type,
    pub body: BlockIr,
    pub locals: Vec<LocalDef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockIr {
    pub stmts: Vec<StmtIr>,
    pub tail: Option<Box<ExprIr>>,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StmtIr {
    Let {
        pattern: PatternIr,
        value: ExprIr,
    },
    LetElse {
        pattern: PatternIr,
        value: ExprIr,
        /// True when `value` is `Maybe<T>` and non-`unknown` patterns match inner `T`.
        unwrap_maybe: bool,
        else_block: BlockIr,
    },
    Assign {
        target: LValueIr,
        value: ExprIr,
    },
    Return(Option<ExprIr>),
    Break,
    Continue,
    Expr(ExprIr),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LValueIr {
    Local(LocalId),
    Deref(Box<LValueIr>),
    Field {
        base: Box<LValueIr>,
        field: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExprIr {
    pub kind: ExprIrKind,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BuiltinFn {
    IsUnknown,
    Len,
    IsEmpty,
    Append,
    Concat,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ExprIrKind {
    Literal(Literal),
    Local(LocalId),
    Table(String),
    FnRef(FnId),
    Builtin(BuiltinFn),
    EnumVariant {
        enum_id: EnumId,
        variant: String,
        fields: EnumVariantInitIr,
    },
    /// First-class tuple-variant constructor `Enum::Variant` used without immediate call.
    EnumTupleCtor {
        enum_id: EnumId,
        variant: String,
    },
    StructLit {
        struct_id: StructId,
        fields: Vec<(String, ExprIr)>,
    },
    /// Anonymous record literal `{ field: expr, ... }` (allowed inside `suite` `test` blocks).
    RecordLit(Vec<(String, ExprIr)>),
    ListLit(Vec<ExprIr>),
    TupleLit(Vec<ExprIr>),
    FieldAccess {
        base: Box<ExprIr>,
        field: String,
    },
    TupleAccess {
        base: Box<ExprIr>,
        index: usize,
    },
    Unary {
        op: UnOp,
        expr: Box<ExprIr>,
    },
    Cast {
        expr: Box<ExprIr>,
        target: ScalarType,
    },
    /// `&place` referencing an existing `var` arena cell (or dereferenced pointer place).
    AddrOfPlace(LValueIr),
    /// `&expr` allocating a fresh arena cell initialized with `expr`.
    AddrOfValue(Box<ExprIr>),
    /// `*expr` reading the pointed-to value.
    Deref(Box<ExprIr>),
    Binary {
        op: BinOp,
        left: Box<ExprIr>,
        right: Box<ExprIr>,
    },
    Call {
        callee: Box<ExprIr>,
        arg: Box<ExprIr>,
    },
    Lambda {
        param: PatternIr,
        param_type: Type,
        body: Box<ExprIr>,
        captures: Vec<LocalId>,
    },
    QueryCallback(QueryCallbackIr),
    Block(BlockIr),
    If {
        cond: Box<ExprIr>,
        then_block: BlockIr,
        else_expr: Option<Box<ExprIr>>,
    },
    IfLet {
        pattern: PatternIr,
        value: Box<ExprIr>,
        unwrap_maybe: bool,
        then_block: BlockIr,
        else_expr: Option<Box<ExprIr>>,
    },
    Match {
        scrutinee: Box<ExprIr>,
        arms: Vec<MatchArmIr>,
    },
    While {
        cond: Box<ExprIr>,
        body: BlockIr,
    },
    For {
        pattern: PatternIr,
        iter: Box<ExprIr>,
        body: BlockIr,
    },
    RelOp {
        base: Box<ExprIr>,
        op: RelOpIr,
    },
    /// Converts `rel R` into a staged `First<R>` (0 or 1 row, lowered with `LIMIT 1`), or
    /// `mod rel R` into `mod First<R>` (without injecting `LIMIT` on `RETURNING`).
    First(Box<ExprIr>),
    /// Converts `rel R` into a staged `One<R>` (exactly 1 row, lowered with `LIMIT 2`), or
    /// `mod rel R` into `mod One<R>` (without injecting `LIMIT` on `RETURNING`).
    One(Box<ExprIr>),
    /// Applies a terminal row-locking clause (`FOR UPDATE` / `FOR SHARE`) to `rel`, `First`, or `One`.
    Lock {
        base: Box<ExprIr>,
        lock: RowLock,
    },
    Insert {
        base: Box<ExprIr>,
        source: InsertSourceIr,
    },
    Update {
        base: Box<ExprIr>,
        updater: Box<ExprIr>,
    },
    UpdateFrom {
        base: Box<ExprIr>,
        source: Box<ExprIr>,
        pred: Box<ExprIr>,
        updater: Box<ExprIr>,
    },
    Delete {
        base: Box<ExprIr>,
    },
    OnConflict {
        base: Box<ExprIr>,
        target: Vec<String>,
        updater: Option<Box<ExprIr>>,
    },
    Returning {
        base: Box<ExprIr>,
        proj: Box<ExprIr>,
    },
    /// Polymorphic `mod::noop` producing a no-op `ModPlan` without executing SQL.
    ModNoop,
    /// Immediately execute a `query` against the active test DB (only emitted inside `CompiledTestSuite`).
    ExecQuery {
        query: String,
        args: Vec<ExprIr>,
    },
    /// Immediately execute a `modify` against the active test DB (only emitted inside `CompiledTestSuite`).
    ExecModify {
        modify: String,
        args: Vec<ExprIr>,
    },
    /// Insert seed rows into a table in the active test DB (only emitted inside `CompiledTestSuite`).
    SeedTable {
        table: String,
        rows: Vec<Vec<(String, ExprIr)>>,
    },
    /// Test assertion (only emitted inside `CompiledTestSuite`).
    Assert {
        kind: AssertKind,
        args: Vec<ExprIr>,
        message: Option<Box<ExprIr>>,
    },
    /// Expect `expr` to fail with a runtime or DB error (only emitted inside `CompiledTestSuite`).
    AssertErr {
        expr: Box<ExprIr>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InsertSourceIr {
    /// Single-row `record_lit` stored as a zero-param `QueryCallbackIr` (`param: Wildcard`,
    /// `body: RecordLit(...)`) so capture snapshotting and callback inlining are shared.
    Values(QueryCallbackIr),
    /// `INSERT INTO table (...) SELECT ...` from an explicit `rel S` expression.
    Rel(Box<ExprIr>),
    /// Single-row `INSERT INTO table (...) VALUES (...)` from a script-phase `Struct` value.
    Struct {
        expr: Box<ExprIr>,
        /// Struct field names (= target column names) and their expected target column types.
        columns: Vec<(String, Type)>,
    },
    /// Multi-row `INSERT INTO table (...) VALUES (...), ...` from a script-phase `List<Struct>`.
    List {
        expr: Box<ExprIr>,
        /// Struct field names (= target column names) and their expected target column types.
        columns: Vec<(String, Type)>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EnumVariantInitIr {
    Unit,
    Tuple(Vec<ExprIr>),
    Struct(Vec<(String, ExprIr)>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchArmIr {
    pub pattern: PatternIr,
    pub guard: Option<ExprIr>,
    pub body: ExprIr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PatternIr {
    Wildcard,
    Binding(LocalId),
    Literal(Literal),
    Tuple(Vec<PatternIr>),
    Struct {
        struct_id: StructId,
        fields: Vec<(String, PatternIr)>,
    },
    EnumVariant {
        enum_id: EnumId,
        variant: String,
        kind: EnumVariantPatternIr,
    },
    Or(Vec<PatternIr>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EnumVariantPatternIr {
    Unit,
    Tuple(Vec<PatternIr>),
    Struct(Vec<(String, PatternIr)>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortKeyIr {
    pub field: String,
    pub dir: SortDir,
    pub unknowns: UnknownsOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowFrameMode {
    Rows,
    Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(u64),
    CurrentRow,
    Following(u64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowFrame {
    pub mode: WindowFrameMode,
    pub start: WindowFrameBound,
    pub end: WindowFrameBound,
}

impl WindowFrame {
    pub fn has_offset(&self) -> bool {
        matches!(
            self.start,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        ) || matches!(
            self.end,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        )
    }

    pub fn to_sql(&self) -> String {
        let mode = match self.mode {
            WindowFrameMode::Rows => "ROWS",
            WindowFrameMode::Range => "RANGE",
        };
        fn fmt_bound(b: WindowFrameBound) -> String {
            match b {
                WindowFrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
                WindowFrameBound::Preceding(n) => format!("{n} PRECEDING"),
                WindowFrameBound::CurrentRow => "CURRENT ROW".to_string(),
                WindowFrameBound::Following(n) => format!("{n} FOLLOWING"),
                WindowFrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
            }
        }
        format!(
            "{mode} BETWEEN {} AND {}",
            fmt_bound(self.start),
            fmt_bound(self.end)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowFnKind {
    RowNumber,
    Rank,
    DenseRank,
    Ntile,
    PercentRank,
    CumeDist,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
}

impl WindowFnKind {
    pub fn sql_name(self) -> &'static str {
        match self {
            Self::RowNumber => "ROW_NUMBER",
            Self::Rank => "RANK",
            Self::DenseRank => "DENSE_RANK",
            Self::Ntile => "NTILE",
            Self::PercentRank => "PERCENT_RANK",
            Self::CumeDist => "CUME_DIST",
            Self::Lag => "LAG",
            Self::Lead => "LEAD",
            Self::FirstValue => "FIRST_VALUE",
            Self::LastValue => "LAST_VALUE",
            Self::NthValue => "NTH_VALUE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelOpIr {
    Filter {
        pred: Box<ExprIr>,
    },
    Map {
        proj: Box<ExprIr>,
    },
    Join {
        kind: JoinKind,
        right: Box<ExprIr>,
        pred: Option<Box<ExprIr>>,
        proj: Option<Box<ExprIr>>,
        /// Same-name equi-join keys auto-merged in 2-argument default flat join.
        merged_keys: Vec<(String, Type)>,
    },
    GroupBy {
        keys: Vec<String>,
        proj: QueryCallbackIr,
    },
    Aggregate {
        proj: QueryCallbackIr,
    },
    Window {
        partition_by: Vec<String>,
        order_by: Vec<SortKeyIr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<WindowFrame>,
        proj: QueryCallbackIr,
    },
    Sort {
        keys: Vec<SortKeyIr>,
    },
    Limit {
        count: Box<ExprIr>,
    },
    Offset {
        count: Box<ExprIr>,
    },
    Distinct,
    SetOp {
        kind: SetOpKind,
        right: Box<ExprIr>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathStep {
    Field(String),
    TupleIndex(usize),
    Deref,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureKind {
    Scalar,
    List,
    Callback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureIr {
    pub index: u32,
    pub local: LocalId,
    pub path: Vec<PathStep>,
    pub kind: CaptureKind,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryParamIr {
    Row(RowId),
    Tuple(Vec<RowId>),
    Wildcard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryCallbackIr {
    pub param: QueryParamIr,
    pub param_type: Type,
    pub body: ScalarIr,
    pub captures: Vec<CaptureIr>,
}

/// Expression AST inside a query callback (`qexpr`) or lowered `RelGraph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScalarIr {
    pub kind: ScalarIrKind,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScalarIrKind {
    Literal(Literal),
    Col {
        row: RowId,
        field: String,
    },
    Row(RowId),
    /// Reference to an un-evaluated script capture inside `QueryCallbackIr`.
    Capture(u32),
    /// Reference to a concrete bound parameter inside `RelGraph`.
    Param(usize),
    Unary {
        op: UnOp,
        expr: Box<ScalarIr>,
    },
    Binary {
        op: BinOp,
        left: Box<ScalarIr>,
        right: Box<ScalarIr>,
    },
    InList {
        expr: Box<ScalarIr>,
        items: Vec<ScalarIr>,
    },
    InCapture {
        expr: Box<ScalarIr>,
        capture: u32,
    },
    InParam {
        expr: Box<ScalarIr>,
        param: usize,
    },
    IsUnknown(Box<ScalarIr>),
    Cast {
        expr: Box<ScalarIr>,
        target: ScalarType,
    },
    If {
        cond: Box<ScalarIr>,
        then_expr: Box<ScalarIr>,
        else_expr: Box<ScalarIr>,
    },
    HostCall {
        name: String,
        args: Vec<ScalarIr>,
    },
    Agg {
        kind: AggKind,
        arg: Option<Box<ScalarIr>>,
    },
    WindowCall {
        kind: WindowFnKind,
        args: Vec<ScalarIr>,
    },
    /// Invocation of a captured `\T -> U` callback (beta-reduced in script phase).
    CallbackCall {
        capture: u32,
        args: Vec<ScalarIr>,
    },
    RecordLit(Vec<(String, ScalarIr)>),
    RecordUpdate {
        base: Box<ScalarIr>,
        assigns: Vec<(String, ScalarIr)>,
        removes: Vec<String>,
        renames: Vec<(String, String)>,
    },
    /// Tuple of staged query expressions (eliminated during beta-reduction before SQL lowering).
    Tuple(Vec<ScalarIr>),
    /// Tuple projection on a staged query expression (eliminated during beta-reduction before SQL lowering).
    TupleIndex {
        expr: Box<ScalarIr>,
        index: usize,
    },
    /// Field projection on a staged non-row expression such as a tuple element
    /// (eliminated during beta-reduction before SQL lowering).
    Field {
        expr: Box<ScalarIr>,
        field: String,
    },
}

/// Final callback-free relational algebra DAG produced by `rpcql-interp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RowLockMode {
    Update,
    Share,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum RowLockWait {
    #[default]
    Wait,
    NoWait,
    SkipLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RowLock {
    pub mode: RowLockMode,
    #[serde(default)]
    pub wait: RowLockWait,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelGraph {
    pub nodes: Vec<RelNode>,
    pub root: RelId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_lock: Option<RowLock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelNode {
    pub id: RelId,
    pub kind: RelNodeKind,
    pub row_type: Type,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RelNodeKind {
    Scan {
        table: String,
    },
    Filter {
        input: RelId,
        row: RowId,
        pred: ScalarIr,
    },
    Map {
        input: RelId,
        row: RowId,
        proj: ScalarIr,
    },
    Join {
        kind: JoinKind,
        left: RelId,
        right: RelId,
        left_row: RowId,
        right_row: RowId,
        pred: Option<ScalarIr>,
        proj: Option<ScalarIr>,
        merged_keys: Vec<(String, Type)>,
    },
    GroupBy {
        input: RelId,
        row: RowId,
        keys: Vec<String>,
        proj: ScalarIr,
    },
    Aggregate {
        input: RelId,
        row: RowId,
        proj: ScalarIr,
    },
    Window {
        input: RelId,
        row: RowId,
        partition_by: Vec<String>,
        order_by: Vec<SortKeyIr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<WindowFrame>,
        proj: ScalarIr,
    },
    Sort {
        input: RelId,
        keys: Vec<SortKeyIr>,
    },
    Limit {
        input: RelId,
        count: u64,
    },
    Offset {
        input: RelId,
        count: u64,
    },
    Distinct {
        input: RelId,
    },
    SetOp {
        kind: SetOpKind,
        left: RelId,
        right: RelId,
    },
}

/// Final callback-free modification plan produced by `rpcql-interp` for a `modify` entry point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModPlan {
    pub table: String,
    pub row_type: RecordType,
    /// Read-only generated columns on `table` (excluded when picking a MySQL no-op upsert column).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub generated: BTreeSet<String>,
    pub kind: ModPlanKind,
    pub returning: Option<ReturningClause>,
}

impl ModPlan {
    /// Constructs a no-op modification plan for `mod::noop` that executes no SQL.
    pub fn noop() -> Self {
        Self {
            table: String::new(),
            row_type: RecordType::empty(),
            generated: BTreeSet::new(),
            kind: ModPlanKind::Noop,
            returning: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ModPlanKind {
    InsertValues {
        columns: Vec<String>,
        values: Vec<ScalarIr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<OnConflictClause>,
    },
    InsertMany {
        columns: Vec<String>,
        rows: Vec<Vec<ScalarIr>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<OnConflictClause>,
    },
    InsertRel {
        columns: Vec<String>,
        source: RelGraph,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<OnConflictClause>,
    },
    Update {
        predicates: Vec<(RowId, ScalarIr)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exists_filters: Vec<ModExistsFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Box<ModUpdateFrom>>,
        assignments: Vec<(String, ScalarIr)>,
        /// RowId referenced by pre-update column reads inside `assignments` (and `from.pred`).
        row: RowId,
    },
    Delete {
        predicates: Vec<(RowId, ScalarIr)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exists_filters: Vec<ModExistsFilter>,
    },
    /// Explicit `mod::noop`; lowers to `Ok(None)` without executing SQL.
    Noop,
}

/// Correlated `EXISTS` (`positive = true`) or `NOT EXISTS` (`positive = false`) predicate attached
/// to an `UPDATE` or `DELETE` via `.filter_join(...)` / `.exclude_join(...)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModExistsFilter {
    pub positive: bool,
    pub source: RelGraph,
    pub left_row: RowId,
    pub right_row: RowId,
    pub pred: ScalarIr,
}

/// Joined source relation attached to `UPDATE` via `.update_from_join(source, pred, updater)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModUpdateFrom {
    pub source: RelGraph,
    pub source_row: RowId,
    pub pred: ScalarIr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OnConflictClause {
    /// Conflict target column names (empty for untargeted `ON CONFLICT DO NOTHING` or MySQL
    /// `ON DUPLICATE KEY UPDATE`).
    pub target: Vec<String>,
    pub action: OnConflictAction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum OnConflictAction {
    DoNothing,
    DoUpdate {
        /// RowId representing the existing conflicting row in the target table.
        existing_row: RowId,
        /// RowId representing the proposed (`EXCLUDED` / `VALUES(...)`) row.
        excluded_row: RowId,
        assignments: Vec<(String, ScalarIr)>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturningClause {
    pub row: RowId,
    pub proj: ScalarIr,
    pub row_type: Type,
    #[serde(default, skip_serializing_if = "RowCardinality::is_many")]
    pub cardinality: RowCardinality,
}

/// Assertion kind used in `suite` `test` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssertKind {
    True,
    Eq,
    Ne,
    BagEq,
}

/// Compiled test-only seed rows for one table block inside a `db` declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledSeedTable {
    pub table: String,
    pub rows: Vec<Vec<(String, ExprIr)>>,
}

/// Compiled named test database fixture (`db <name> [from <parent>] { ... }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTestDb {
    pub id: usize,
    pub module: Vec<String>,
    pub suite: String,
    pub name: String,
    pub parent: Option<usize>,
    pub seeds: Vec<CompiledSeedTable>,
}

/// One labeled case inside a parameterized test's `params { ... }` block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTestCase {
    pub label: String,
    pub args: Vec<ExprIr>,
}

/// Compiled `test` declaration inside a `suite`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTest {
    pub name: String,
    pub db: Option<usize>,
    pub named_params: Vec<(String, Type)>,
    pub param: PatternIr,
    pub param_type: Type,
    pub body: BlockIr,
    pub locals: Vec<LocalDef>,
    /// Empty for non-parameterized tests (which run once with no arguments).
    pub cases: Vec<CompiledTestCase>,
}

/// Compiled `suite` declaration. Kept separate from [`CompiledModule`] so test edits never
/// affect production output or `content_hash`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTestSuite {
    pub module: Vec<String>,
    pub name: String,
    pub tests: Vec<CompiledTest>,
}

/// Full compiled test plan for a project. `module` contains all queries and modifications
/// across loaded modules (including unexported ones) for in-test execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledTestPlan {
    pub module: CompiledModule,
    pub dbs: Vec<CompiledTestDb>,
    pub suites: Vec<CompiledTestSuite>,
}

/// Concrete bound parameter passed alongside `RelGraph` / `ModPlan` to the DB driver/SPI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamValue<S> {
    Scalar(S),
    Unknown,
    List(Vec<Option<S>>),
}

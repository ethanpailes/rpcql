pub mod backend;
pub mod catalog;
pub mod dialect;
pub mod hash;
pub mod interface;
pub mod ir;
pub mod ops;
pub mod prune;
pub mod span;
pub mod types;

pub use backend::{
    BACKEND_PROTOCOL_VERSION, Backend, BackendRegistry, DialectInfo, EmittedArtifact,
    ExplainRequest, NamedFnSig, ScalarTypeInfo, SubprocessBackend, TestCaseOutcome, TestSummary,
};
pub use catalog::{
    find_ddl_symbol_span, load_catalog_from_ddl_files, load_catalog_from_json,
    load_catalog_from_json_file, Catalog, SchemaMismatch, SchemaMismatchError, TableSchema,
    FORMAT_VERSION,
};
pub use hash::sha256_hex;
pub use dialect::{
    Capabilities, Dialect, DialectError, FnSig, HostRuntime, MockDialect, ParamBinding, ParamShape,
    SqlQuery,
};
pub use interface::{
    qualify_name, InterfaceEnum, InterfaceField, InterfaceMod, InterfaceModReturn, InterfaceQuery,
    InterfaceRecordType, InterfaceSchema, InterfaceStruct, InterfaceType, InterfaceVariant,
    InterfaceVariantKind,
};
pub use ir::{
    AssertKind, BlockIr, BuiltinFn, CaptureIr, CaptureKind, CompiledModule, CompiledSeedTable,
    CompiledTest, CompiledTestCase, CompiledTestDb, CompiledTestPlan, CompiledTestSuite,
    EnumVariantInitIr,
    EnumVariantPatternIr, ExprIr, ExprIrKind, InsertSourceIr, LValueIr, LocalDef, MatchArmIr,
    ModExistsFilter, ModPlan, ModPlanKind, ModUpdateFrom, OnConflictAction, OnConflictClause, ParamValue, PathStep, PatternIr,
    QueryCallbackIr, QueryParamIr, RelGraph, RelNode, RelNodeKind, RelOpIr, ReturningClause,
    RowLock, RowLockMode, RowLockWait, ScalarIr, ScalarIrKind, ScriptFn, ScriptMod,
    ScriptQuery, SortKeyIr, StmtIr, WindowFnKind, WindowFrame, WindowFrameBound, WindowFrameMode,
};
pub use ops::{AggKind, BinOp, JoinKind, Literal, SetOpKind, SortDir, UnOp, UnknownsOrder};
pub use prune::{compute_needed_cols, expand_record};
pub use span::{LineIndex, Span, Spanned};
pub use types::{
    EnumDef, EnumId, EnumVariantDef, EnumVariantKind, FnId, LocalId, ModId, QueryId, RecordType,
    RelId, RowCardinality, RowId, ScalarType, StructDef, StructFieldDef, StructId, Type,
};

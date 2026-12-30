pub mod catalog;
pub mod dialect;
pub mod hash;
pub mod interface;
pub mod ir;
pub mod ops;
pub mod prune;
pub mod span;
pub mod types;

pub use catalog::{Catalog, SchemaMismatch, SchemaMismatchError, TableSchema, FORMAT_VERSION};
pub use hash::sha256_hex;
pub use dialect::{
    Dialect, DialectError, FnSig, HostRuntime, MockDialect, ParamBinding, ParamShape, SqlQuery,
};
pub use interface::{
    InterfaceEnum, InterfaceField, InterfaceQuery, InterfaceRecordType, InterfaceSchema,
    InterfaceStruct, InterfaceType, InterfaceVariant, InterfaceVariantKind,
};
pub use ir::{
    BlockIr, BuiltinFn, CaptureIr, CaptureKind, CompiledModule, EnumVariantInitIr,
    EnumVariantPatternIr, ExprIr, ExprIrKind, LValueIr, LocalDef, MatchArmIr, ParamValue,
    PathStep, PatternIr, QueryCallbackIr, QueryParamIr, RelGraph, RelNode, RelNodeKind, RelOpIr,
    ScalarIr, ScalarIrKind, ScriptFn, ScriptQuery, SortKeyIr, StmtIr,
};
pub use ops::{AggKind, BinOp, JoinKind, Literal, SetOpKind, SortDir, UnOp, UnknownsOrder};
pub use prune::{compute_needed_cols, expand_record};
pub use span::{Span, Spanned};
pub use types::{
    EnumDef, EnumId, EnumVariantDef, EnumVariantKind, FnId, LocalId, QueryId, RecordType, RelId,
    RowId, ScalarType, StructDef, StructFieldDef, StructId, Type,
};

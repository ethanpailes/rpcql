//! Pure-Rust MySQL / MariaDB dialect, offline DDL interpreter, client-side script planner,
//! live schema verification helpers, and a language-agnostic plan-only C ABI.

pub mod ddl;
pub mod dialect;
pub mod ffi;
pub mod runtime;
pub mod schema;
pub mod sql;

pub use dialect::{MariadbDialect, MysqlDialect};
pub use runtime::{
    MysqlError, MysqlParamJson, MysqlPlanner, MysqlRuntime, MysqlScalar, PlannedQuerySlot,
    PlannedQuerySlotJson, PlannedQueryValue, PlannedQueryValueJson, PlannedSql, PlannedSqlJson,
    REL_SLOT_KEY,
};
pub use schema::{
    MYSQL_INTROSPECT_SQL, MysqlColumnInfo, attach_full_schema_hint, catalog_from_mysql_columns,
    verify_module_mysql_schema, verify_mysql_schema,
};

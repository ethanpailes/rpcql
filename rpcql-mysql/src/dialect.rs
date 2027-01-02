use crate::{ddl, sql};
use rpcql_core::{
    Catalog, Dialect, DialectError, FnSig, ModPlan, ParamShape, RelGraph, ScalarType, SqlQuery,
    Type,
};

/// Engine flavor shared by [`MysqlDialect`] (MySQL 8+) and [`MariadbDialect`] (MariaDB 10.6+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MysqlFlavor {
    Mysql,
    Mariadb,
}

/// Pure-Rust MySQL 8+ compile-time dialect (no live database or libmysqlclient dependency).
#[derive(Debug, Default, Clone, Copy)]
pub struct MysqlDialect;

/// Pure-Rust MariaDB compile-time dialect sharing `rpcql-mysql`'s planner and DDL loader.
#[derive(Debug, Default, Clone, Copy)]
pub struct MariadbDialect;

impl Dialect for MysqlDialect {
    fn name(&self) -> &str {
        "mysql"
    }

    fn is_scalar(&self, name: &str) -> bool {
        self.scalar_types().contains(&name)
    }

    fn capabilities(&self) -> rpcql_core::Capabilities {
        rpcql_core::Capabilities {
            returning: false,
            full_outer_join: false,
            targeted_on_conflict: false,
            framed_ranking_windows: false,
            row_locking: true,
            row_lock_share_modifiers: true,
            row_lock_outer_join: true,
        }
    }

    fn scalar_types(&self) -> Vec<&str> {
        vec![
            "bool",
            "int",
            "float8",
            "numeric",
            "text",
            "blob",
            "datetime",
            "timestamp",
            "date",
            "time",
            "json",
        ]
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool {
        matches!(ty.as_str(), "int" | "float8" | "numeric")
    }

    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        let (a, b) = (from.as_str(), to.as_str());
        if !self.is_scalar(a) || !self.is_scalar(b) {
            return false;
        }
        if a == b || a == "text" || b == "text" {
            return true;
        }
        let is_num_or_bool = |s: &str| matches!(s, "bool" | "int" | "float8" | "numeric");
        let is_num = |s: &str| matches!(s, "int" | "float8" | "numeric");
        let is_temporal = |s: &str| matches!(s, "date" | "datetime" | "timestamp" | "time");
        if (is_num_or_bool(a) && is_num_or_bool(b))
            || (is_temporal(a) && (is_temporal(b) || is_num(b)))
            || (is_num_or_bool(a) && b == "json")
            || (a == "json" && is_num(b))
            || (a == "blob" && is_num_or_bool(b))
            || (is_num_or_bool(a) && b == "blob")
        {
            return true;
        }
        false
    }

    fn is_orderable(&self, ty: &ScalarType) -> bool {
        self.is_scalar(ty.as_str()) && ty.as_str() != "json"
    }

    fn is_equatable(&self, ty: &ScalarType) -> bool {
        self.is_scalar(ty.as_str()) && ty.as_str() != "json"
    }

    fn float_literal_type(&self) -> ScalarType {
        ScalarType::new("float8")
    }

    fn string_literal_type(&self) -> ScalarType {
        ScalarType::new("text")
    }

    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        match ty.as_str() {
            "int" | "float8" => Some(ScalarType::new("float8")),
            "numeric" => Some(ScalarType::new("numeric")),
            _ => None,
        }
    }

    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        let text = Type::scalar("text");
        let int = Type::int();
        let float8 = Type::scalar("float8");
        let bool_t = Type::bool();
        let dt = Type::scalar("datetime");
        let date = Type::scalar("date");
        match name {
            "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "md5" => Some(FnSig {
                params: vec![text.clone()],
                ret: text,
            }),
            "length" | "char_length" | "octet_length" => Some(FnSig {
                params: vec![text],
                ret: int,
            }),
            "instr" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: int,
            }),
            "like" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: bool_t,
            }),
            "concat" => Some(FnSig {
                params: vec![text.clone(), text.clone()],
                ret: text,
            }),
            "replace" => Some(FnSig {
                params: vec![text.clone(), text.clone(), text.clone()],
                ret: text,
            }),
            "substr" | "substring" => Some(FnSig {
                params: vec![text.clone(), int.clone(), int],
                ret: text,
            }),
            "abs" => Some(FnSig {
                params: vec![int.clone()],
                ret: int,
            }),
            "round" | "ceil" | "ceiling" | "floor" => Some(FnSig {
                params: vec![float8.clone()],
                ret: float8,
            }),
            "now" | "current_timestamp" => Some(FnSig {
                params: vec![],
                ret: dt,
            }),
            "curdate" | "current_date" => Some(FnSig {
                params: vec![],
                ret: date,
            }),
            "uuid" => Some(FnSig {
                params: vec![],
                ret: text,
            }),
            _ => None,
        }
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        vec![
            "lower",
            "upper",
            "trim",
            "ltrim",
            "rtrim",
            "md5",
            "length",
            "char_length",
            "octet_length",
            "instr",
            "like",
            "concat",
            "replace",
            "substr",
            "substring",
            "abs",
            "round",
            "ceil",
            "ceiling",
            "floor",
            "now",
            "current_timestamp",
            "curdate",
            "current_date",
            "uuid",
        ]
    }

    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError> {
        ddl::load_schema_ddl(ddl)
    }

    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        sql::lower_with_flavor(graph, param_shapes, MysqlFlavor::Mysql)
    }

    fn lower_mod_to_sql(
        &self,
        plan: &ModPlan,
        param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        sql::lower_mod_with_flavor(plan, param_shapes, MysqlFlavor::Mysql)
    }
}

impl Dialect for MariadbDialect {
    fn name(&self) -> &str {
        "mariadb"
    }

    fn is_scalar(&self, name: &str) -> bool {
        MysqlDialect.is_scalar(name)
    }

    fn capabilities(&self) -> rpcql_core::Capabilities {
        rpcql_core::Capabilities {
            returning: false,
            full_outer_join: false,
            targeted_on_conflict: false,
            framed_ranking_windows: false,
            row_locking: true,
            row_lock_share_modifiers: false,
            row_lock_outer_join: true,
        }
    }

    fn scalar_types(&self) -> Vec<&str> {
        MysqlDialect.scalar_types()
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool {
        MysqlDialect.is_numeric(ty)
    }

    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        MysqlDialect.can_cast(from, to)
    }

    fn is_orderable(&self, ty: &ScalarType) -> bool {
        MysqlDialect.is_orderable(ty)
    }

    fn is_equatable(&self, ty: &ScalarType) -> bool {
        MysqlDialect.is_equatable(ty)
    }

    fn float_literal_type(&self) -> ScalarType {
        MysqlDialect.float_literal_type()
    }

    fn string_literal_type(&self) -> ScalarType {
        MysqlDialect.string_literal_type()
    }

    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        MysqlDialect.avg_return_type(ty)
    }

    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        MysqlDialect.scalar_fn_sig(name)
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        MysqlDialect.scalar_fn_names()
    }

    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError> {
        MysqlDialect.load_schema_ddl(ddl)
    }

    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        sql::lower_with_flavor(graph, param_shapes, MysqlFlavor::Mariadb)
    }

    fn lower_mod_to_sql(
        &self,
        plan: &ModPlan,
        param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        sql::lower_mod_with_flavor(plan, param_shapes, MysqlFlavor::Mariadb)
    }
}

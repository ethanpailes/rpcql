use crate::{ddl, sql};
use rpcql_core::{
    Catalog, Dialect, DialectError, FnSig, ModPlan, ParamShape, RelGraph, ScalarType, SqlQuery,
    Type,
};

/// Pure-Rust MySQL / MariaDB compile-time dialect (no live database or libmysqlclient dependency).
#[derive(Debug, Default, Clone, Copy)]
pub struct MysqlDialect;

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
        sql::lower(graph, param_shapes)
    }

    fn lower_mod_to_sql(
        &self,
        plan: &ModPlan,
        param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        sql::lower_mod(plan, param_shapes)
    }
}

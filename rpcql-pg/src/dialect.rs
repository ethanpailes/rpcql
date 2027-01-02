use crate::{ddl, sql};
use rpcql_core::{
    Catalog, Dialect, DialectError, FnSig, ModPlan, ParamShape, RelGraph, ScalarType, SqlQuery,
    Type,
};

/// Pure-Rust PostgreSQL compile-time dialect (no `pgrx` or libpq dependency).
#[derive(Debug, Default, Clone, Copy)]
pub struct PgDialect;

impl Dialect for PgDialect {
    fn name(&self) -> &str {
        "postgres"
    }

    fn is_scalar(&self, name: &str) -> bool {
        self.scalar_types().contains(&name)
    }

    fn capabilities(&self) -> rpcql_core::Capabilities {
        rpcql_core::Capabilities {
            row_lock_outer_join: false,
            ..rpcql_core::Capabilities::default()
        }
    }

    fn scalar_types(&self) -> Vec<&str> {
        vec![
            "bool",
            "int",
            "float8",
            "numeric",
            "text",
            "bytea",
            "uuid",
            "timestamp",
            "timestamptz",
            "date",
            "time",
            "interval",
            "json",
            "jsonb",
            "inet",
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

    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        let (a, b) = (from.as_str(), to.as_str());
        if !self.is_scalar(a) || !self.is_scalar(b) {
            return false;
        }
        if a == b || a == "text" || b == "text" {
            return true;
        }
        let is_num = |s: &str| matches!(s, "int" | "float8" | "numeric");
        if is_num(a) && is_num(b) {
            return true;
        }
        matches!(
            (a, b),
            ("date", "timestamp" | "timestamptz")
                | ("timestamp", "date" | "timestamptz" | "time")
                | ("timestamptz", "date" | "timestamp" | "time")
                | ("time", "interval")
                | ("interval", "time")
                | ("json", "jsonb")
                | ("jsonb", "json")
        )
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
        let tstz = Type::scalar("timestamptz");
        let date = Type::scalar("date");
        let uuid = Type::scalar("uuid");
        match name {
            "lower" | "upper" | "trim" | "btrim" | "ltrim" | "rtrim" | "md5" => Some(FnSig {
                params: vec![text.clone()],
                ret: text,
            }),
            "length" | "char_length" | "octet_length" => Some(FnSig {
                params: vec![text],
                ret: int,
            }),
            "strpos" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: int,
            }),
            "like" | "ilike" => Some(FnSig {
                params: vec![text.clone(), text],
                ret: bool_t,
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
            "round" | "ceil" | "floor" => Some(FnSig {
                params: vec![float8.clone()],
                ret: float8,
            }),
            "now" => Some(FnSig {
                params: vec![],
                ret: tstz,
            }),
            "current_date" => Some(FnSig {
                params: vec![],
                ret: date,
            }),
            "date_trunc" => Some(FnSig {
                params: vec![text, tstz.clone()],
                ret: tstz,
            }),
            "gen_random_uuid" => Some(FnSig {
                params: vec![],
                ret: uuid,
            }),
            _ => None,
        }
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        vec![
            "lower",
            "upper",
            "trim",
            "btrim",
            "ltrim",
            "rtrim",
            "md5",
            "length",
            "char_length",
            "octet_length",
            "strpos",
            "like",
            "ilike",
            "replace",
            "substr",
            "substring",
            "abs",
            "round",
            "ceil",
            "floor",
            "now",
            "current_date",
            "date_trunc",
            "gen_random_uuid",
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

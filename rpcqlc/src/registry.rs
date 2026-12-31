use crate::{explain, mysql_test, pg_test};
use rpcql_core::{
    Backend, BackendRegistry, CompiledModule, CompiledTestPlan, Dialect, EmittedArtifact,
    ExplainRequest, TestSummary,
};
use rpcql_mysql::{MariadbDialect, MysqlDialect};
use rpcql_pg::PgDialect;
use rpcql_sqlite::SqliteDialect;
use serde_json::Value as JsonValue;
use std::sync::Arc;

struct SqliteBackend;
struct PgBackend;
struct MysqlBackend {
    mariadb: bool,
}

impl Backend for SqliteBackend {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn dialect(&self) -> &dyn Dialect {
        &SqliteDialect
    }

    fn run_tests(
        &self,
        plan: &CompiledTestPlan,
        ddl_sql: &str,
        _db_url: Option<&str>,
        filter: Option<&str>,
    ) -> Result<TestSummary, String> {
        rpcql_sqlite::run_test_plan(plan, ddl_sql, filter)
    }

    fn explain(&self, req: ExplainRequest<'_>) -> Result<String, String> {
        explain::explain_sqlite(req)
    }
}

impl Backend for PgBackend {
    fn name(&self) -> &str {
        "postgres"
    }

    fn dialect(&self) -> &dyn Dialect {
        &PgDialect
    }

    fn emit_artifacts(
        &self,
        module_name: &str,
        module: &CompiledModule,
        options: &JsonValue,
    ) -> Result<Vec<EmittedArtifact>, String> {
        let versioned = options
            .get("versioned")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let sql = if versioned {
            rpcql_pg::emit_sql_wrappers_versioned(module_name, module)
        } else {
            rpcql_pg::emit_sql_wrappers(module_name, module)
        }
        .map_err(|e| format!("failed to emit PostgreSQL wrapper SQL: {e}"))?;
        Ok(vec![EmittedArtifact {
            filename: format!("{module_name}.sql"),
            content: sql,
        }])
    }

    fn run_tests(
        &self,
        plan: &CompiledTestPlan,
        ddl_sql: &str,
        db_url: Option<&str>,
        filter: Option<&str>,
    ) -> Result<TestSummary, String> {
        let url = db_url.ok_or_else(|| {
            "`--db-url <url>` (or `RPCQL_TEST_DB_URL`) is required to run `rpcql test` against PostgreSQL"
                .to_string()
        })?;
        pg_test::run_test_plan(plan, ddl_sql, url, filter)
    }

    fn explain(&self, req: ExplainRequest<'_>) -> Result<String, String> {
        explain::explain_pg(req)
    }
}

impl Backend for MysqlBackend {
    fn name(&self) -> &str {
        if self.mariadb { "mariadb" } else { "mysql" }
    }

    fn dialect(&self) -> &dyn Dialect {
        if self.mariadb {
            &MariadbDialect
        } else {
            &MysqlDialect
        }
    }

    fn run_tests(
        &self,
        plan: &CompiledTestPlan,
        ddl_sql: &str,
        db_url: Option<&str>,
        filter: Option<&str>,
    ) -> Result<TestSummary, String> {
        let url = db_url.ok_or_else(|| {
            "`--db-url <url>` (or `RPCQL_TEST_DB_URL`) is required to run `rpcql test` against MySQL/MariaDB"
                .to_string()
        })?;
        mysql_test::run_test_plan(plan, ddl_sql, url, filter)
    }

    fn explain(&self, req: ExplainRequest<'_>) -> Result<String, String> {
        explain::explain_mysql(req, self.mariadb)
    }
}

pub(crate) fn builtin_registry() -> BackendRegistry {
    let mut registry = BackendRegistry::new();
    registry.register(Arc::new(SqliteBackend));
    registry.register(Arc::new(PgBackend));
    registry.register(Arc::new(MysqlBackend { mariadb: false }));
    registry.register(Arc::new(MysqlBackend { mariadb: true }));
    registry
}

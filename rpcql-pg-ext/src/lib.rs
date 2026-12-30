//! Thin `pgrx` extension crate embedding `rpcql-interp` and `rpcql-pg`.
//!
//! Excluded from the root Cargo workspace so `cargo test` runs without `cargo-pgrx`
//! or PostgreSQL development headers. See `TESTING.md` for setup and test commands.

use rpcql_core::{
    Catalog, CompiledModule, Dialect, ParamBinding, ParamShape, ParamValue, SqlQuery,
    FORMAT_VERSION,
};
use rpcql_interp::Interpreter;
use rpcql_pg::{
    attach_full_schema_hint, decode_query_args_json, verify_module_pg_schema, PgColumnInfo,
    PgDialect, PgRuntime, PgScalar, PG_INTROSPECT_SQL,
};
use std::cell::RefCell;
use std::collections::HashMap;

::pgrx::pg_module_magic!(name, version);

thread_local! {
    /// Maps each module name to the SHA-256 content hash of the `CompiledModule` whose schema
    /// was last verified in this PostgreSQL backend. Verification runs lazily on first use (and
    /// again whenever the module's stored content hash changes) rather than in `_PG_init()`,
    /// because `_PG_init()` has no database connection under `shared_preload_libraries` (and
    /// `rpcql.modules` may not exist yet during `CREATE EXTENSION`).
    static VERIFIED_MODULES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

pgrx::extension_sql!(
    r#"
    CREATE SCHEMA IF NOT EXISTS rpcql;
    CREATE TABLE IF NOT EXISTS rpcql.modules (
        name TEXT PRIMARY KEY,
        format_version INTEGER NOT NULL,
        payload JSONB NOT NULL
    );
    "#,
    name = "rpcql_modules_table",
    bootstrap,
);

#[pgrx::pg_schema]
mod rpcql {
    use pgrx::prelude::*;

    /// Executes a compiled `rpcql` query stored in `rpcql.modules`.
    ///
    /// Called by the typed `CREATE OR REPLACE FUNCTION rpcql."<query>"(...)` wrappers
    /// emitted by `rpcqlc compile --dialect postgres --pg-sql-out ...`.
    #[pg_extern(name = "_exec", stable)]
    fn rpcql_exec(
        module_name: &str,
        query_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::iter::SetOfIterator<'static, pgrx::JsonB> {
        let rows = match crate::exec_inner(module_name, query_name, args.0) {
            Ok(rows) => rows,
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        };
        pgrx::iter::SetOfIterator::new(rows)
    }

    /// Verifies that the live PostgreSQL catalog is compatible with `module_name`'s
    /// `referenced_schema` (ignoring extra columns and allowing `Maybe<T>` -> `T`), raising a
    /// PostgreSQL `ERROR` on mismatch. Always bypasses and updates the per-backend cache.
    #[pg_extern(name = "check_schema", stable)]
    fn rpcql_check_schema(module_name: &str) {
        let res = crate::load_module(module_name).and_then(|(m, hash)| {
            crate::verify_live_module_schema(&m)?;
            Ok(hash)
        });
        match res {
            Ok(hash) => {
                crate::VERIFIED_MODULES.with(|m| {
                    m.borrow_mut().insert(module_name.to_string(), hash);
                });
            }
            Err(msg) => {
                crate::VERIFIED_MODULES.with(|m| m.borrow_mut().remove(module_name));
                pgrx::error!("rpcql: {msg}");
            }
        }
    }
}

fn ensure_schema_verified(
    module_name: &str,
    content_hash: &str,
    module: &CompiledModule,
) -> Result<(), String> {
    let already_verified = VERIFIED_MODULES
        .with(|m| m.borrow().get(module_name).map(String::as_str) == Some(content_hash));
    if already_verified {
        return Ok(());
    }
    verify_live_module_schema(module)?;
    VERIFIED_MODULES.with(|m| {
        m.borrow_mut()
            .insert(module_name.to_string(), content_hash.to_string());
    });
    Ok(())
}

fn exec_inner(
    module_name: &str,
    query_name: &str,
    args_json: serde_json::Value,
) -> Result<Vec<pgrx::JsonB>, String> {
    let (module, content_hash) = load_module(module_name)?;
    ensure_schema_verified(module_name, &content_hash, &module)?;

    let query = module
        .queries
        .iter()
        .find(|q| q.name == query_name)
        .ok_or_else(|| format!("unknown query `{query_name}` in module `{module_name}`"))?;
    let typed_args = decode_query_args_json(&module, query, &args_json)?;

    let interp = Interpreter::new(&module, &PgRuntime);
    let eval_out = interp
        .eval_query(query_name, typed_args)
        .map_err(|e| format!("script error: {e}"))?;

    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let SqlQuery {
        sql,
        param_bindings,
    } = PgDialect
        .lower_to_sql(&eval_out.graph, &shapes)
        .map_err(|e| format!("SQL lowering error: {e}"))?;

    let wrapped_sql = format!("SELECT row_to_json(_q)::jsonb FROM ({sql}) AS _q");

    pgrx::Spi::connect(|client| {
        let spi_args = build_spi_args(&eval_out.params, &param_bindings)?;
        let table = client
            .select(&wrapped_sql, None, &spi_args)
            .map_err(|e| format!("SPI error: {e}"))?;
        let mut out = Vec::new();
        for row in table {
            if let Some(jb) = row
                .get::<pgrx::JsonB>(1)
                .map_err(|e| format!("SPI row decode error: {e}"))?
            {
                out.push(jb);
            }
        }
        Ok(out)
    })
}

fn load_module(module_name: &str) -> Result<(CompiledModule, String), String> {
    let payload_json = load_module_payload(module_name)?;
    let module: CompiledModule = serde_json::from_value(payload_json)
        .map_err(|e| format!("failed to deserialize module `{module_name}`: {e}"))?;
    if module.format_version != FORMAT_VERSION {
        return Err(format!(
            "module `{module_name}` format_version {} does not match runtime {FORMAT_VERSION}",
            module.format_version
        ));
    }
    if module.dialect != "postgres" {
        return Err(format!(
            "module `{module_name}` targets dialect `{}`, expected `postgres`",
            module.dialect
        ));
    }
    let hash = module
        .content_hash()
        .map_err(|e| format!("failed to hash module `{module_name}`: {e}"))?;
    Ok((module, hash))
}

fn introspect_tables(catalog: &Catalog) -> Result<Vec<PgColumnInfo>, String> {
    if catalog.tables.is_empty() {
        return Ok(Vec::new());
    }
    let table_names: Vec<String> = catalog.tables.keys().cloned().collect();
    pgrx::Spi::connect(|client| {
        let args = [pgrx::datum::DatumWithOid::from(table_names)];
        let table = client
            .select(PG_INTROSPECT_SQL, None, &args)
            .map_err(|e| format!("failed to introspect PostgreSQL schema: {e}"))?;
        let mut out = Vec::new();
        for row in table {
            let table_name: String = row
                .get(1)
                .map_err(|e| format!("schema introspection decode error: {e}"))?
                .ok_or_else(|| "unexpected NULL table_name in schema introspection".to_string())?;
            let column_name: String = row
                .get(2)
                .map_err(|e| format!("schema introspection decode error: {e}"))?
                .ok_or_else(|| "unexpected NULL column_name in schema introspection".to_string())?;
            let type_name: String = row
                .get(3)
                .map_err(|e| format!("schema introspection decode error: {e}"))?
                .ok_or_else(|| "unexpected NULL type_name in schema introspection".to_string())?;
            let is_enum: bool = row
                .get(4)
                .map_err(|e| format!("schema introspection decode error: {e}"))?
                .unwrap_or(false);
            let not_null: bool = row
                .get(5)
                .map_err(|e| format!("schema introspection decode error: {e}"))?
                .unwrap_or(false);
            out.push(PgColumnInfo {
                table: table_name,
                column: column_name,
                type_name,
                is_enum,
                not_null,
            });
        }
        Ok::<_, String>(out)
    })
}

fn verify_live_module_schema(module: &CompiledModule) -> Result<(), String> {
    let cols = introspect_tables(&module.referenced_schema)?;
    if let Err(mut err) = verify_module_pg_schema(module, &cols) {
        if let Ok(full_cols) = introspect_tables(&module.schema) {
            attach_full_schema_hint(&mut err, &module.schema, &full_cols);
        }
        return Err(err.to_string());
    }
    Ok(())
}

fn load_module_payload(module_name: &str) -> Result<serde_json::Value, String> {
    let found: Option<pgrx::JsonB> = pgrx::Spi::connect(|client| {
        let args = [pgrx::datum::DatumWithOid::from(module_name)];
        let table = client.select(
            "SELECT payload FROM rpcql.modules WHERE name = $1",
            Some(1),
            &args,
        )?;
        table.first().get_one::<pgrx::JsonB>()
    })
    .map_err(|e| format!("failed to load module `{module_name}`: {e}"))?;
    found
        .map(|jb| jb.0)
        .ok_or_else(|| format!("module `{module_name}` is not installed in rpcql.modules"))
}

fn build_spi_args(
    params: &[ParamValue<PgScalar>],
    bindings: &[ParamBinding],
) -> Result<Vec<pgrx::datum::DatumWithOid<'static>>, String> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let arg = match binding {
            ParamBinding::Whole(idx) => match &params[*idx] {
                ParamValue::Scalar(s) => scalar_to_spi_arg(s),
                ParamValue::Unknown => {
                    pgrx::datum::DatumWithOid::null_oid(pgrx::pg_sys::UNKNOWNOID)
                }
                ParamValue::List(items) => list_to_spi_arg(items)?,
            },
            ParamBinding::ListElem { param, index } => match &params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => scalar_to_spi_arg(s),
                    None => pgrx::datum::DatumWithOid::null_oid(pgrx::pg_sys::UNKNOWNOID),
                },
                _ => return Err("expected list param for ListElem binding".to_string()),
            },
        };
        out.push(arg);
    }
    Ok(out)
}

fn scalar_to_spi_arg(s: &PgScalar) -> pgrx::datum::DatumWithOid<'static> {
    match s {
        PgScalar::Bool(b) => pgrx::datum::DatumWithOid::from(*b),
        PgScalar::Int(i) => pgrx::datum::DatumWithOid::from(*i),
        PgScalar::Float8(f) => pgrx::datum::DatumWithOid::from(*f),
        PgScalar::Text(t)
        | PgScalar::Numeric(t)
        | PgScalar::Uuid(t)
        | PgScalar::Timestamp(t)
        | PgScalar::Timestamptz(t)
        | PgScalar::Date(t)
        | PgScalar::Time(t)
        | PgScalar::Interval(t)
        | PgScalar::Json(t)
        | PgScalar::Jsonb(t)
        | PgScalar::Inet(t)
        | PgScalar::Opaque { value: t, .. } => pgrx::datum::DatumWithOid::from(t.clone()),
        PgScalar::Bytea(b) => pgrx::datum::DatumWithOid::from(b.clone()),
    }
}

fn list_to_spi_arg(
    items: &[Option<PgScalar>],
) -> Result<pgrx::datum::DatumWithOid<'static>, String> {
    let sample = items.iter().flatten().next();
    let Some(first) = sample else {
        let nulls: Vec<Option<String>> = vec![None; items.len()];
        return Ok(pgrx::datum::DatumWithOid::from(nulls));
    };
    match first {
        PgScalar::Bool(_) => {
            let v: Vec<Option<bool>> = items
                .iter()
                .map(|it| match it {
                    Some(PgScalar::Bool(b)) => Ok(Some(*b)),
                    None => Ok(None),
                    other => Err(format!("heterogeneous bool list element: {other:?}")),
                })
                .collect::<Result<_, _>>()?;
            Ok(pgrx::datum::DatumWithOid::from(v))
        }
        PgScalar::Int(_) => {
            let v: Vec<Option<i64>> = items
                .iter()
                .map(|it| match it {
                    Some(PgScalar::Int(i)) => Ok(Some(*i)),
                    None => Ok(None),
                    other => Err(format!("heterogeneous int list element: {other:?}")),
                })
                .collect::<Result<_, _>>()?;
            Ok(pgrx::datum::DatumWithOid::from(v))
        }
        PgScalar::Float8(_) => {
            let v: Vec<Option<f64>> = items
                .iter()
                .map(|it| match it {
                    Some(PgScalar::Float8(f)) => Ok(Some(*f)),
                    None => Ok(None),
                    other => Err(format!("heterogeneous float8 list element: {other:?}")),
                })
                .collect::<Result<_, _>>()?;
            Ok(pgrx::datum::DatumWithOid::from(v))
        }
        PgScalar::Bytea(_) => {
            let v: Vec<Option<Vec<u8>>> = items
                .iter()
                .map(|it| match it {
                    Some(PgScalar::Bytea(b)) => Ok(Some(b.clone())),
                    None => Ok(None),
                    other => Err(format!("heterogeneous bytea list element: {other:?}")),
                })
                .collect::<Result<_, _>>()?;
            Ok(pgrx::datum::DatumWithOid::from(v))
        }
        _ => {
            let v: Vec<Option<String>> = items
                .iter()
                .map(|it| match it {
                    Some(
                        PgScalar::Text(t)
                        | PgScalar::Numeric(t)
                        | PgScalar::Uuid(t)
                        | PgScalar::Timestamp(t)
                        | PgScalar::Timestamptz(t)
                        | PgScalar::Date(t)
                        | PgScalar::Time(t)
                        | PgScalar::Interval(t)
                        | PgScalar::Json(t)
                        | PgScalar::Jsonb(t)
                        | PgScalar::Inet(t)
                        | PgScalar::Opaque { value: t, .. },
                    ) => Ok(Some(t.clone())),
                    None => Ok(None),
                    other => Err(format!("heterogeneous text list element: {other:?}")),
                })
                .collect::<Result<_, _>>()?;
            Ok(pgrx::datum::DatumWithOid::from(v))
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use rpcql_core::Dialect;
    use rpcql_pg::{emit_sql_wrappers, PgDialect};

    const TEST_DDL: &str = r#"
CREATE TYPE user_status AS ENUM ('active', 'paused');

CREATE TABLE users (
    user_id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    status user_status NOT NULL,
    age INT,
    bio TEXT
);

CREATE TABLE orders (
    order_id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL,
    amount INT NOT NULL
);

CREATE TABLE audit_log (
    id INT PRIMARY KEY,
    detail TEXT NOT NULL
);
"#;

    const TEST_SRC: &str = r#"
import table users;
import table orders;

enum SortBy { Name, TotalDesc }

struct Filter {
    only_active: bool,
    sort_by: SortBy,
    limit: Maybe<int>,
    offset: int,
}

/// Summarize user orders with dynamic filtering and sorting.
query summarize(f: Filter) {
    var u = users;
    if f.only_active {
        u = u.filter(\r -> r.status == "active");
    }
    let joined = u.left_join(orders, \(u, o) -> u.user_id == o.user_id);
    let grouped = joined.group_by((:user_id, :name), \r -> {
        user_id: r.user_id,
        name: r.name,
        order_count: count(r.order_id),
        total_spent: sum(r.amount),
    });
    let sorted = match f.sort_by {
        SortBy::Name => grouped.sort(:name asc),
        SortBy::TotalDesc => grouped.sort(:total_spent desc unknowns_last, :user_id asc),
    };
    var out = sorted.offset(f.offset);
    if let n = f.limit {
        out = out.limit(n);
    }
    out
}

query by_ids(ids: List<int>) {
    users.filter(\u -> u.user_id in ids).sort(:user_id asc).map(\u -> { user_id: u.user_id, name: u.name })
}

query search(pat: text) {
    users.filter(\u -> ilike(u.name, pat) && !is_unknown(u.age)).map(\u -> { name: u.name })
}

query cte_setop() {
    let active = users.filter(\u -> u.status == "active").map(\u -> { user_id: u.user_id, name: u.name });
    active.union(active).sort(:user_id asc).map(\u -> { name: u.name })
}
"#;

    fn install_fixture(module_name: &str) -> rpcql_core::CompiledModule {
        pgrx::Spi::run(TEST_DDL).unwrap();
        pgrx::Spi::run(
            r#"
INSERT INTO users (user_id, name, status, age) VALUES
    (1, 'Alice', 'active', 30),
    (2, 'Bob', 'active', NULL),
    (3, 'Carol', 'paused', 25);

INSERT INTO orders (order_id, user_id, amount) VALUES
    (10, 1, 100),
    (11, 1, 50),
    (12, 3, 200);
"#,
        )
        .unwrap();
        let cat = PgDialect.load_schema_ddl(TEST_DDL).unwrap();
        let compiled = rpcql_compiler::compile(TEST_SRC, &cat, &PgDialect).unwrap();
        let wrappers = emit_sql_wrappers(module_name, &compiled.module).unwrap();
        pgrx::Spi::run(&wrappers).unwrap();
        compiled.module
    }

    #[pg_test]
    fn end_to_end_generated_wrappers_and_schema_check() {
        install_fixture("e2e_mod");

        pgrx::Spi::run("SELECT rpcql.check_schema('e2e_mod');").unwrap();

        let summary: Vec<(i64, String, i64, Option<i64>)> = pgrx::Spi::connect(|client| {
            let table = client.select(
                r#"SELECT user_id, name, order_count, total_spent
                   FROM rpcql.summarize('{"only_active": true, "sort_by": "TotalDesc", "offset": 0}'::jsonb)"#,
                None,
                &[],
            )?;
            let mut rows = Vec::new();
            for row in table {
                rows.push((
                    row.get::<i64>(1)?.unwrap(),
                    row.get::<String>(2)?.unwrap(),
                    row.get::<i64>(3)?.unwrap(),
                    row.get::<i64>(4)?,
                ));
            }
            Ok::<_, pgrx::spi::SpiError>(rows)
        })
        .unwrap();
        assert_eq!(
            summary,
            vec![
                (1, "Alice".to_string(), 2, Some(150)),
                (2, "Bob".to_string(), 0, None),
            ]
        );

        let by_ids: Vec<String> = pgrx::Spi::connect(|client| {
            let table = client.select(
                "SELECT name FROM rpcql.by_ids(ARRAY[3, 1]::bigint[])",
                None,
                &[],
            )?;
            let mut rows = Vec::new();
            for row in table {
                rows.push(row.get::<String>(1)?.unwrap());
            }
            Ok::<_, pgrx::spi::SpiError>(rows)
        })
        .unwrap();
        assert_eq!(by_ids, vec!["Alice", "Carol"]);

        let empty_count = pgrx::Spi::get_one::<i64>(
            "SELECT count(*) FROM rpcql.by_ids(ARRAY[]::bigint[])",
        )
        .unwrap();
        assert_eq!(empty_count, Some(0));

        let found = pgrx::Spi::get_one::<String>(
            "SELECT name FROM rpcql.search('ali%')",
        )
        .unwrap();
        assert_eq!(found.as_deref(), Some("Alice"));

        // SQL injection string is bound safely as a parameter.
        let inj_count = pgrx::Spi::get_one::<i64>(
            "SELECT count(*) FROM rpcql.search(''' OR ''1''=''1')",
        )
        .unwrap();
        assert_eq!(inj_count, Some(0));

        let cte_names: Vec<String> = pgrx::Spi::connect(|client| {
            let table = client.select("SELECT name FROM rpcql.cte_setop()", None, &[])?;
            let mut rows = Vec::new();
            for row in table {
                rows.push(row.get::<String>(1)?.unwrap());
            }
            Ok::<_, pgrx::spi::SpiError>(rows)
        })
        .unwrap();
        assert_eq!(cte_names, vec!["Alice", "Bob"]);
    }

    #[pg_test]
    fn schema_verification_rollout_safety_and_drift() {
        let module = install_fixture("drift_mod");
        crate::verify_live_module_schema(&module).unwrap();

        // Extra unrelated table is ignored.
        pgrx::Spi::run("CREATE TABLE unrelated_tbl (x INT);").unwrap();
        crate::verify_live_module_schema(&module).unwrap();

        // Safe rollout changes: adding a column, dropping an unreferenced column/table,
        // and narrowing Maybe<T> -> T all pass (even on a fresh backend).
        pgrx::Spi::run("ALTER TABLE users ADD COLUMN nickname TEXT;").unwrap();
        pgrx::Spi::run("ALTER TABLE users DROP COLUMN bio;").unwrap();
        pgrx::Spi::run("DROP TABLE audit_log;").unwrap();
        pgrx::Spi::run("UPDATE users SET age = 0 WHERE age IS NULL;").unwrap();
        pgrx::Spi::run("ALTER TABLE users ALTER COLUMN age SET NOT NULL;").unwrap();
        crate::verify_live_module_schema(&module).unwrap();

        // Executing a fresh (never-verified) module after safe rollout succeeds.
        let c = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])")
            .unwrap();
        assert_eq!(c, Some(1));

        // Breaking changes on referenced columns/tables fail, with a hint about additional
        // full-schema incompatibilities (here: missing `users.bio` and `audit_log`).
        pgrx::Spi::run("ALTER TABLE users ALTER COLUMN name DROP NOT NULL;").unwrap();
        let err = crate::verify_live_module_schema(&module).unwrap_err();
        assert!(err.contains("column `users.name` type mismatch"), "got: {err}");
        assert!(err.contains("2 additional differences"), "got: {err}");

        pgrx::Spi::run("ALTER TABLE orders ALTER COLUMN amount TYPE TEXT;").unwrap();
        let err = crate::verify_live_module_schema(&module).unwrap_err();
        assert!(err.contains("column `orders.amount` type mismatch"), "got: {err}");

        pgrx::Spi::run("ALTER TABLE users DROP COLUMN age;").unwrap();
        let err = crate::verify_live_module_schema(&module).unwrap_err();
        assert!(err.contains("missing column `users.age`"), "got: {err}");

        pgrx::Spi::run("DROP TABLE orders;").unwrap();
        let err = crate::verify_live_module_schema(&module).unwrap_err();
        assert!(err.contains("missing table `orders`"), "got: {err}");
    }

    #[pg_test(
        error = "rpcql: database schema does not match compiled module (1 mismatch):\n  - missing column `users.age` (expected `Maybe<int>`)"
    )]
    fn exec_fails_fast_when_referenced_column_drifts() {
        install_fixture("fail_fast_mod");
        pgrx::Spi::run("ALTER TABLE users DROP COLUMN age;").unwrap();
        let _ = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])");
    }

    #[pg_test]
    fn schema_verified_once_per_backend_and_invalidated_by_content_hash() {
        let mut module = install_fixture("once_mod");
        let c1 = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])")
            .unwrap();
        assert_eq!(c1, Some(1));

        // Dropping a referenced column `age` is not re-checked while the module hash is unchanged.
        pgrx::Spi::run("ALTER TABLE users DROP COLUMN age;").unwrap();
        let c2 = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])")
            .unwrap();
        assert_eq!(c2, Some(1));

        // Updating the stored module changes its content hash, triggering re-verification.
        module.queries[0].doc = Some("Updated doc".to_string());
        let updated_json = serde_json::to_string(&module).unwrap();
        pgrx::Spi::run(&format!(
            "UPDATE rpcql.modules SET payload = '{updated_json}'::jsonb WHERE name = 'once_mod'"
        ))
        .unwrap();
        let err = crate::exec_inner("once_mod", "by_ids", serde_json::json!([[1]])).unwrap_err();
        assert!(err.contains("missing column `users.age`"), "got: {err}");
    }
}

#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {}

    #[must_use]
    pub fn postgresql_conf_options() -> Vec<&'static str> {
        vec![]
    }
}

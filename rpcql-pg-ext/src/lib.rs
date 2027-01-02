//! Thin `pgrx` extension crate embedding `rpcql-interp` and `rpcql-pg`.
//!
//! Excluded from the root Cargo workspace so `cargo test` runs without `cargo-pgrx`
//! or PostgreSQL development headers. See `TESTING.md` for setup and test commands.

use rpcql_core::{
    Catalog, CompiledModule, Dialect, ParamBinding, ParamShape, ParamValue, RowCardinality,
    SqlQuery, FORMAT_VERSION,
};
use rpcql_interp::{Budgets, EnumTemplatePayload, Interpreter, ResultTemplate};
use rpcql_pg::{
    attach_full_schema_hint, decode_mod_args_json, decode_query_args_json,
    verify_module_pg_schema, PgColumnInfo, PgDialect, PgRuntime, PgScalar, PG_INTROSPECT_SQL,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

::pgrx::pg_module_magic!(name, version);

static GUC_MAX_STEPS: pgrx::guc::GucSetting<i32> =
    pgrx::guc::GucSetting::<i32>::new(100_000);
static GUC_MAX_CALL_DEPTH: pgrx::guc::GucSetting<i32> =
    pgrx::guc::GucSetting::<i32>::new(128);
static GUC_MAX_AST_NODES: pgrx::guc::GucSetting<i32> =
    pgrx::guc::GucSetting::<i32>::new(50_000);
static GUC_MAX_ARENA_CELLS: pgrx::guc::GucSetting<i32> =
    pgrx::guc::GucSetting::<i32>::new(10_000);

#[pgrx::pg_guard]
pub extern "C-unwind" fn _PG_init() {
    pgrx::guc::GucRegistry::define_int_guc(
        c"rpcql.max_steps",
        c"Maximum script-phase interpreter steps per query.",
        c"Maximum number of script-phase evaluation steps permitted per rpcql query invocation.",
        &GUC_MAX_STEPS,
        1,
        i32::MAX,
        pgrx::guc::GucContext::Userset,
        pgrx::guc::GucFlags::default(),
    );
    pgrx::guc::GucRegistry::define_int_guc(
        c"rpcql.max_call_depth",
        c"Maximum script-phase call depth per query.",
        c"Maximum script function recursion depth permitted per rpcql query invocation.",
        &GUC_MAX_CALL_DEPTH,
        1,
        i32::MAX,
        pgrx::guc::GucContext::Userset,
        pgrx::guc::GucFlags::default(),
    );
    pgrx::guc::GucRegistry::define_int_guc(
        c"rpcql.max_ast_nodes",
        c"Maximum expanded callback AST nodes per query.",
        c"Maximum number of AST nodes allowed during query callback beta-reduction.",
        &GUC_MAX_AST_NODES,
        1,
        i32::MAX,
        pgrx::guc::GucContext::Userset,
        pgrx::guc::GucFlags::default(),
    );
    pgrx::guc::GucRegistry::define_int_guc(
        c"rpcql.max_arena_cells",
        c"Maximum pointer arena cells per query.",
        c"Maximum number of script-phase pointer arena allocations per rpcql query invocation.",
        &GUC_MAX_ARENA_CELLS,
        1,
        i32::MAX,
        pgrx::guc::GucContext::Userset,
        pgrx::guc::GucFlags::default(),
    );
}

fn current_budgets() -> Budgets {
    Budgets {
        max_steps: GUC_MAX_STEPS.get().max(1) as usize,
        max_call_depth: GUC_MAX_CALL_DEPTH.get().max(1) as usize,
        max_ast_nodes: GUC_MAX_AST_NODES.get().max(1) as usize,
        max_arena_cells: GUC_MAX_ARENA_CELLS.get().max(1) as usize,
        ..Budgets::default()
    }
}

type ModuleKey = (String, String);

#[derive(Default)]
struct ModuleCache {
    committed: HashMap<ModuleKey, Rc<CompiledModule>>,
    pending: HashMap<ModuleKey, Rc<CompiledModule>>,
    xact_callbacks_registered: bool,
}

thread_local! {
    /// Per-backend cache of verified, deserialized `CompiledModule`s keyed by
    /// `(module_name, content_hash)`. Entries inserted during an uncommitted transaction live
    /// in `pending` until commit so rolled-back transactions cannot poison the cache.
    static MODULE_CACHE: RefCell<ModuleCache> = RefCell::new(ModuleCache::default());
}

fn register_cache_xact_callbacks() {
    pgrx::register_xact_callback(pgrx::PgXactCallbackEvent::Commit, || {
        MODULE_CACHE.with(|c| {
            if let Ok(mut cache) = c.try_borrow_mut() {
                let pending = std::mem::take(&mut cache.pending);
                cache.committed.extend(pending);
                cache.xact_callbacks_registered = false;
            }
        });
    });
    pgrx::register_xact_callback(pgrx::PgXactCallbackEvent::Abort, || {
        MODULE_CACHE.with(|c| {
            if let Ok(mut cache) = c.try_borrow_mut() {
                cache.pending.clear();
                cache.xact_callbacks_registered = false;
            }
        });
    });
}

pgrx::extension_sql!(
    r#"
    CREATE SCHEMA IF NOT EXISTS rpcql;
    CREATE TABLE IF NOT EXISTS rpcql.modules (
        name TEXT NOT NULL,
        content_hash TEXT NOT NULL,
        format_version INTEGER NOT NULL,
        payload JSONB NOT NULL,
        PRIMARY KEY (name, content_hash)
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
    /// Called by the typed `CREATE OR REPLACE FUNCTION` wrappers emitted by
    /// `rpcqlc compile --dialect postgres --pg-sql-out ...`.
    #[pg_extern(name = "_exec", stable)]
    fn rpcql_exec(
        module_name: &str,
        content_hash: &str,
        query_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::iter::SetOfIterator<'static, pgrx::JsonB> {
        let rows = match crate::exec_inner(module_name, content_hash, query_name, args.0, false) {
            Ok(rows) => rows,
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        };
        pgrx::iter::SetOfIterator::new(rows)
    }

    /// Executes a compiled `rpcql` query returning a composite or single-row value (`First<R>`,
    /// `One<R>`, scalar, `Maybe`, struct, enum, tuple, list) as a single `JSONB` document.
    #[pg_extern(name = "_exec_value", stable)]
    fn rpcql_exec_value(
        module_name: &str,
        content_hash: &str,
        query_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::JsonB {
        match crate::exec_value_inner(module_name, content_hash, query_name, args.0, false) {
            Ok(val) => pgrx::JsonB(val),
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        }
    }

    /// Volatile variant of `_exec` for queries using `.lock_for_update` / `.lock_for_share`.
    #[pg_extern(name = "_exec_volatile", volatile)]
    fn rpcql_exec_volatile(
        module_name: &str,
        content_hash: &str,
        query_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::iter::SetOfIterator<'static, pgrx::JsonB> {
        let rows = match crate::exec_inner(module_name, content_hash, query_name, args.0, true) {
            Ok(rows) => rows,
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        };
        pgrx::iter::SetOfIterator::new(rows)
    }

    /// Volatile variant of `_exec_value` for composite/single-row queries using row locking.
    #[pg_extern(name = "_exec_value_volatile", volatile)]
    fn rpcql_exec_value_volatile(
        module_name: &str,
        content_hash: &str,
        query_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::JsonB {
        match crate::exec_value_inner(module_name, content_hash, query_name, args.0, true) {
            Ok(val) => pgrx::JsonB(val),
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        }
    }

    /// Called by generated `modify` wrappers returning rows (`RETURNING ...`).
    #[pg_extern(name = "_exec_mod", volatile)]
    fn rpcql_exec_mod(
        module_name: &str,
        content_hash: &str,
        mod_name: &str,
        args: pgrx::JsonB,
    ) -> pgrx::iter::SetOfIterator<'static, pgrx::JsonB> {
        let rows = match crate::exec_mod_rows_inner(module_name, content_hash, mod_name, args.0) {
            Ok(rows) => rows,
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        };
        pgrx::iter::SetOfIterator::new(rows)
    }

    /// Called by generated `modify` wrappers returning an affected-row count (`mod int`).
    #[pg_extern(name = "_exec_mod_count", volatile)]
    fn rpcql_exec_mod_count(
        module_name: &str,
        content_hash: &str,
        mod_name: &str,
        args: pgrx::JsonB,
    ) -> i64 {
        match crate::exec_mod_count_inner(module_name, content_hash, mod_name, args.0) {
            Ok(count) => count,
            Err(msg) => pgrx::error!("rpcql: {msg}"),
        }
    }

    /// Verifies that the live PostgreSQL catalog is compatible with `(module_name, content_hash)`'s
    /// `referenced_schema` (ignoring extra columns and allowing `Maybe<T>` -> `T`), raising a
    /// PostgreSQL `ERROR` on mismatch. Always bypasses and updates the per-backend cache.
    #[pg_extern(name = "check_schema", stable)]
    fn rpcql_check_schema(module_name: &str, content_hash: &str) {
        let key = (module_name.to_string(), content_hash.to_string());
        let res = crate::load_module_uncached(module_name, content_hash).and_then(|m| {
            crate::verify_live_module_schema(&m)?;
            Ok(std::rc::Rc::new(m))
        });
        match res {
            Ok(module) => {
                crate::cache_verified_module(key, module);
            }
            Err(msg) => {
                crate::MODULE_CACHE.with(|c| {
                    let mut cache = c.borrow_mut();
                    cache.committed.remove(&key);
                    cache.pending.remove(&key);
                });
                pgrx::error!("rpcql: {msg}");
            }
        }
    }
}

fn cache_verified_module(key: ModuleKey, module: Rc<CompiledModule>) {
    let need_callbacks = MODULE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.pending.insert(key, module);
        if !cache.xact_callbacks_registered {
            cache.xact_callbacks_registered = true;
            true
        } else {
            false
        }
    });
    if need_callbacks {
        register_cache_xact_callbacks();
    }
}

fn get_verified_module(
    module_name: &str,
    content_hash: &str,
) -> Result<Rc<CompiledModule>, String> {
    let cached = MODULE_CACHE.with(|c| {
        let cache = c.borrow();
        let key = (module_name.to_string(), content_hash.to_string());
        cache
            .committed
            .get(&key)
            .or_else(|| cache.pending.get(&key))
            .cloned()
    });
    if let Some(module) = cached {
        return Ok(module);
    }
    let module = load_module_uncached(module_name, content_hash)?;
    verify_live_module_schema(&module)?;
    let rc = Rc::new(module);
    cache_verified_module(
        (module_name.to_string(), content_hash.to_string()),
        Rc::clone(&rc),
    );
    Ok(rc)
}

fn exec_inner(
    module_name: &str,
    content_hash: &str,
    query_name: &str,
    args_json: serde_json::Value,
    volatile: bool,
) -> Result<Vec<pgrx::JsonB>, String> {
    let module = get_verified_module(module_name, content_hash)?;

    let query = module
        .queries
        .iter()
        .find(|q| q.name == query_name)
        .ok_or_else(|| format!("unknown query `{query_name}` in module `{module_name}`"))?;
    let typed_args = decode_query_args_json(&module, query, &args_json)?;

    let interp = Interpreter::new(&module, &PgRuntime).with_budgets(current_budgets());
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

    let run_query = |params: &[rpcql_core::ParamValue<PgScalar>],
                     bindings: &[ParamBinding]|
     -> Result<Vec<pgrx::JsonB>, String> {
        if volatile {
            pgrx::Spi::connect_mut(|client| {
                let spi_args = build_spi_args(params, bindings)?;
                let table = client
                    .update(&wrapped_sql, None, &spi_args)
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
        } else {
            pgrx::Spi::connect(|client| {
                let spi_args = build_spi_args(params, bindings)?;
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
    };
    run_query(&eval_out.params, &param_bindings)
}

fn exec_value_inner(
    module_name: &str,
    content_hash: &str,
    query_name: &str,
    args_json: serde_json::Value,
    volatile: bool,
) -> Result<serde_json::Value, String> {
    let module = get_verified_module(module_name, content_hash)?;
    let query = module
        .queries
        .iter()
        .find(|q| q.name == query_name)
        .ok_or_else(|| format!("unknown query `{query_name}` in module `{module_name}`"))?;
    let typed_args = decode_query_args_json(&module, query, &args_json)?;

    let interp = Interpreter::new(&module, &PgRuntime).with_budgets(current_budgets());
    let eval_out = interp
        .eval_query_value(query_name, typed_args)
        .map_err(|e| format!("script error: {e}"))?;

    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let mut lowered_slots = Vec::with_capacity(eval_out.queries.len());
    for slot in &eval_out.queries {
        let lowered = PgDialect
            .lower_to_sql(&slot.graph, &shapes)
            .map_err(|e| format!("SQL lowering error: {e}"))?;
        lowered_slots.push((slot.cardinality, lowered));
    }

    let slot_results: Vec<serde_json::Value> = if lowered_slots.is_empty() {
        Vec::new()
    } else {
        let exec_slot = |wrapped_sql: &str,
                         params: &[rpcql_core::ParamValue<PgScalar>],
                         bindings: &[ParamBinding]|
         -> Result<Vec<serde_json::Value>, String> {
            if volatile {
                pgrx::Spi::connect_mut(|client| {
                    let spi_args = build_spi_args(params, bindings)?;
                    let table = client
                        .update(wrapped_sql, None, &spi_args)
                        .map_err(|e| format!("SPI error: {e}"))?;
                    let mut rows = Vec::new();
                    for row in table {
                        if let Some(jb) = row
                            .get::<pgrx::JsonB>(1)
                            .map_err(|e| format!("SPI row decode error: {e}"))?
                        {
                            rows.push(jb.0);
                        }
                    }
                    Ok(rows)
                })
            } else {
                pgrx::Spi::connect(|client| {
                    let spi_args = build_spi_args(params, bindings)?;
                    let table = client
                        .select(wrapped_sql, None, &spi_args)
                        .map_err(|e| format!("SPI error: {e}"))?;
                    let mut rows = Vec::new();
                    for row in table {
                        if let Some(jb) = row
                            .get::<pgrx::JsonB>(1)
                            .map_err(|e| format!("SPI row decode error: {e}"))?
                        {
                            rows.push(jb.0);
                        }
                    }
                    Ok(rows)
                })
            }
        };
        let mut results = Vec::with_capacity(lowered_slots.len());
        for (cardinality, SqlQuery { sql, param_bindings }) in &lowered_slots {
            let wrapped_sql = format!("SELECT row_to_json(_q)::jsonb FROM ({sql}) AS _q");
            let rows = exec_slot(&wrapped_sql, &eval_out.params, param_bindings)?;
                let val = match cardinality {
                    RowCardinality::Many => serde_json::Value::Array(rows),
                    RowCardinality::Optional => rows.into_iter().next().unwrap_or(serde_json::Value::Null),
                    RowCardinality::One => match rows.len() {
                        0 => return Err(format!("query `{query_name}`: `one()` expected exactly 1 row, got 0")),
                        1 => rows.into_iter().next().unwrap(),
                        _ => return Err(format!("query `{query_name}`: `one()` expected exactly 1 row, got more than 1")),
                    },
                };
                results.push(val);
            }
            results
    };

    render_pg_template(&eval_out.template, &slot_results)
}

fn pg_scalar_to_json(scalar: &PgScalar) -> serde_json::Value {
    match scalar {
        PgScalar::Bool(b) => serde_json::Value::Bool(*b),
        PgScalar::Int(i) => serde_json::Value::Number((*i).into()),
        PgScalar::Float8(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        PgScalar::Bytea(bytes) => {
            let mut hex = String::with_capacity(2 + bytes.len() * 2);
            hex.push_str("\\x");
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(hex, "{b:02x}");
            }
            serde_json::Value::String(hex)
        }
        PgScalar::Json(s) | PgScalar::Jsonb(s) => {
            serde_json::from_str(s).unwrap_or_else(|_| serde_json::Value::String(s.clone()))
        }
        PgScalar::Numeric(s)
        | PgScalar::Text(s)
        | PgScalar::Uuid(s)
        | PgScalar::Timestamp(s)
        | PgScalar::Timestamptz(s)
        | PgScalar::Date(s)
        | PgScalar::Time(s)
        | PgScalar::Interval(s)
        | PgScalar::Inet(s)
        | PgScalar::Opaque { value: s, .. } => serde_json::Value::String(s.clone()),
    }
}

fn render_pg_template(
    tpl: &ResultTemplate<PgScalar>,
    slots: &[serde_json::Value],
) -> Result<serde_json::Value, String> {
    match tpl {
        ResultTemplate::Scalar(s) => Ok(pg_scalar_to_json(s)),
        ResultTemplate::Unknown | ResultTemplate::Unit => Ok(serde_json::Value::Null),
        ResultTemplate::Tuple(items) | ResultTemplate::List(items) => items
            .iter()
            .map(|it| render_pg_template(it, slots))
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        ResultTemplate::Struct { fields, .. } => {
            let mut obj = serde_json::Map::with_capacity(fields.len());
            for (k, v) in fields {
                obj.insert(k.clone(), render_pg_template(v, slots)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        ResultTemplate::Enum { variant, payload, .. } => match payload {
            EnumTemplatePayload::Unit => Ok(serde_json::Value::String(variant.clone())),
            EnumTemplatePayload::Tuple(items) => {
                let inner = if items.len() == 1 {
                    render_pg_template(&items[0], slots)?
                } else {
                    serde_json::Value::Array(
                        items
                            .iter()
                            .map(|it| render_pg_template(it, slots))
                            .collect::<Result<Vec<_>, _>>()?,
                    )
                };
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), inner);
                Ok(serde_json::Value::Object(obj))
            }
            EnumTemplatePayload::Struct(fields) => {
                let mut inner = serde_json::Map::with_capacity(fields.len());
                for (k, v) in fields {
                    inner.insert(k.clone(), render_pg_template(v, slots)?);
                }
                let mut obj = serde_json::Map::new();
                obj.insert(variant.clone(), serde_json::Value::Object(inner));
                Ok(serde_json::Value::Object(obj))
            }
        },
        ResultTemplate::Query(idx) => slots
            .get(*idx)
            .cloned()
            .ok_or_else(|| format!("missing materialized result for query slot {idx}")),
    }
}

fn lower_mod_call(
    module_name: &str,
    content_hash: &str,
    mod_name: &str,
    args_json: serde_json::Value,
) -> Result<(Option<(SqlQuery, Vec<ParamValue<PgScalar>>)>, RowCardinality), String> {
    let module = get_verified_module(module_name, content_hash)?;
    let modify = module
        .modifications
        .iter()
        .find(|m| m.name == mod_name)
        .ok_or_else(|| format!("unknown modify `{mod_name}` in module `{module_name}`"))?;
    let typed_args = decode_mod_args_json(&module, modify, &args_json)?;

    let interp = Interpreter::new(&module, &PgRuntime).with_budgets(current_budgets());
    let eval_out = interp
        .eval_modify(mod_name, typed_args)
        .map_err(|e| format!("script error: {e}"))?;

    let cardinality = eval_out
        .return_type
        .mod_return_row()
        .map(|(c, _)| c)
        .unwrap_or(RowCardinality::Many);
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = rpcql_pg::sql::lower_mod_with_catalog(
        &eval_out.plan,
        &shapes,
        Some(&module.schema),
    )
    .map_err(|e| format!("SQL lowering error: {e}"))?;

    Ok((lowered.map(|q| (q, eval_out.params)), cardinality))
}

fn exec_mod_rows_inner(
    module_name: &str,
    content_hash: &str,
    mod_name: &str,
    args_json: serde_json::Value,
) -> Result<Vec<pgrx::JsonB>, String> {
    let (lowered, cardinality) = lower_mod_call(module_name, content_hash, mod_name, args_json)?;
    let Some((
        SqlQuery {
            sql,
            param_bindings,
        },
        params,
    )) = lowered
    else {
        if cardinality == RowCardinality::One {
            return Err(format!("modify `{mod_name}` expected exactly 1 row, got 0"));
        }
        return Ok(Vec::new());
    };

    let wrapped_sql = format!("WITH _m AS ({sql}) SELECT row_to_json(_m)::jsonb FROM _m");
    let mut out = pgrx::Spi::connect_mut(|client| {
        let spi_args = build_spi_args(&params, &param_bindings)?;
        let table = client
            .update(&wrapped_sql, None, &spi_args)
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
        Ok::<_, String>(out)
    })?;

    match cardinality {
        RowCardinality::Many => Ok(out),
        RowCardinality::Optional => {
            out.truncate(1);
            Ok(out)
        }
        RowCardinality::One => {
            if out.len() != 1 {
                return Err(format!(
                    "modify `{mod_name}` expected exactly 1 row, got {}",
                    out.len()
                ));
            }
            Ok(out)
        }
    }
}

fn exec_mod_count_inner(
    module_name: &str,
    content_hash: &str,
    mod_name: &str,
    args_json: serde_json::Value,
) -> Result<i64, String> {
    let (
        Some((
            SqlQuery {
                sql,
                param_bindings,
            },
            params,
        )),
        _,
    ) = lower_mod_call(module_name, content_hash, mod_name, args_json)?
    else {
        return Ok(0);
    };

    pgrx::Spi::connect_mut(|client| {
        let spi_args = build_spi_args(&params, &param_bindings)?;
        let table = client
            .update(&sql, None, &spi_args)
            .map_err(|e| format!("SPI error: {e}"))?;
        Ok(table.len() as i64)
    })
}

fn load_module_uncached(module_name: &str, expected_hash: &str) -> Result<CompiledModule, String> {
    let payload_json = load_module_payload(module_name, expected_hash)?;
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
    let actual_hash = module
        .content_hash()
        .map_err(|e| format!("failed to hash module `{module_name}`: {e}"))?;
    if actual_hash != expected_hash {
        return Err(format!(
            "module `{module_name}` content hash mismatch: expected `{expected_hash}`, payload hashes to `{actual_hash}`"
        ));
    }
    Ok(module)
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

fn load_module_payload(
    module_name: &str,
    content_hash: &str,
) -> Result<serde_json::Value, String> {
    let found: Option<pgrx::JsonB> = pgrx::Spi::connect(|client| {
        let args = [
            pgrx::datum::DatumWithOid::from(module_name),
            pgrx::datum::DatumWithOid::from(content_hash),
        ];
        let table = client.select(
            "SELECT payload FROM rpcql.modules WHERE name = $1 AND content_hash = $2",
            Some(1),
            &args,
        )?;
        table.first().get_one::<pgrx::JsonB>()
    })
    .map_err(|e| format!("failed to load module `{module_name}`: {e}"))?;
    found.map(|jb| jb.0).ok_or_else(|| {
        format!("module `{module_name}` (hash `{content_hash}`) is not installed in rpcql.modules")
    })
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
                ParamValue::Unknown => pgrx::datum::DatumWithOid::null::<String>(),
                ParamValue::List(items) => list_to_spi_arg(items)?,
            },
            ParamBinding::ListElem { param, index } => match &params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => scalar_to_spi_arg(s),
                    None => pgrx::datum::DatumWithOid::null::<String>(),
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
        // Non-primitive scalars (and all `Maybe<T>` params) carry an explicit
        // `CAST($k AS <TYPE>)` emitted by `rpcql-pg`, and `text`-mapped columns (including
        // PostgreSQL ENUMs) are cast to `TEXT` at scan time.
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
    use rpcql_pg::{emit_sql_wrappers, emit_sql_wrappers_versioned, PgDialect};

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
import schema::users;
import schema::orders;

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
    let grouped = joined.group_by(:user_id, :name, \r -> {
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
        let module = install_fixture("e2e_mod");
        let hash = module.content_hash().unwrap();

        pgrx::Spi::run(&format!("SELECT rpcql.check_schema('e2e_mod', '{hash}');")).unwrap();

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
    fn schema_verified_once_per_backend_and_keyed_by_content_hash() {
        let module_v1 = install_fixture("once_mod");
        let hash_v1 = module_v1.content_hash().unwrap();
        let c1 = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])")
            .unwrap();
        assert_eq!(c1, Some(1));

        // Dropping a referenced column `age` is not re-checked while `(name, hash_v1)` is cached.
        pgrx::Spi::run("ALTER TABLE users DROP COLUMN age;").unwrap();
        let c2 = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.by_ids(ARRAY[1]::bigint[])")
            .unwrap();
        assert_eq!(c2, Some(1));

        // Installing a v2 module with a different content hash misses the cache and fails fast.
        let mut module_v2 = module_v1;
        module_v2.queries[0].doc = Some("Updated doc".to_string());
        let hash_v2 = module_v2.content_hash().unwrap();
        assert_ne!(hash_v1, hash_v2);
        let wrappers_v2 = emit_sql_wrappers("once_mod", &module_v2).unwrap();
        pgrx::Spi::run(&wrappers_v2).unwrap();
        let err = crate::exec_inner("once_mod", &hash_v2, "by_ids", serde_json::json!([[1]]), false)
            .unwrap_err();
        assert!(err.contains("missing column `users.age`"), "got: {err}");
    }

    #[pg_test]
    fn postgres_type_matrix_joins_and_null_in_lists() {
        let ddl = r#"
CREATE TYPE color AS ENUM ('red', 'blue');

CREATE TABLE things (
    id BIGSERIAL PRIMARY KEY,
    flag BOOLEAN NOT NULL,
    ratio DOUBLE PRECISION NOT NULL,
    price NUMERIC(10, 2) NOT NULL,
    label TEXT NOT NULL,
    raw BYTEA NOT NULL,
    uid UUID NOT NULL,
    ts TIMESTAMP NOT NULL,
    tstz TIMESTAMPTZ NOT NULL,
    d DATE NOT NULL,
    tm TIME NOT NULL,
    iv INTERVAL NOT NULL,
    js JSON NOT NULL,
    jsb JSONB NOT NULL,
    ip INET NOT NULL,
    c color NOT NULL
);

CREATE TABLE left_t (k INT PRIMARY KEY, lv TEXT NOT NULL);
CREATE TABLE right_t (k INT PRIMARY KEY, rv TEXT NOT NULL);
"#;
        pgrx::Spi::run(ddl).unwrap();
        pgrx::Spi::run(
            r#"
INSERT INTO things (flag, ratio, price, label, raw, uid, ts, tstz, d, tm, iv, js, jsb, ip, c) VALUES (
    true,
    1.5,
    19.99,
    'widget',
    E'\\xdeadbeef'::bytea,
    '550e8400-e29b-41d4-a716-446655440000'::uuid,
    '2026-01-02 03:04:05'::timestamp,
    '2026-01-02 03:04:05+00'::timestamptz,
    '2026-01-02'::date,
    '03:04:05'::time,
    '1 day 2 hours'::interval,
    '{"a":1}'::json,
    '{"b":2}'::jsonb,
    '10.0.0.1'::inet,
    'red'::color
);
INSERT INTO left_t VALUES (1, 'l1'), (2, 'l2');
INSERT INTO right_t VALUES (2, 'r2'), (3, 'r3');
"#,
        )
        .unwrap();

        let src = r#"
import schema::things;
import schema::left_t;
import schema::right_t;

query match_all_types(
    flag: bool,
    ratio: float8,
    price: numeric,
    label: text,
    raw: bytea,
    uid: uuid,
    ts: timestamp,
    tstz: timestamptz,
    d: date,
    tm: time,
    iv: interval,
    jsb: jsonb,
    ip: inet,
    c: text,
    colors: List<text>,
    uids: List<uuid>,
) {
    things
        .filter(\t ->
            t.flag == flag
            && t.ratio == ratio
            && t.price == price
            && t.label == label
            && t.raw == raw
            && t.uid == uid
            && t.ts == ts
            && t.tstz == tstz
            && t.d == d
            && t.tm == tm
            && t.iv == iv
            && t.jsb == jsb
            && t.ip == ip
            && t.c == c
            && t.c in colors
            && t.uid in uids
        )
        .map(\t -> {
            id: t.id,
            raw: t.raw,
            uid: t.uid,
            price: t.price,
            jsb: t.jsb,
            echo: label,
        })
}

query with_maybe_ids(ids: List<Maybe<int>>) {
    things.filter(\t -> t.id in ids).map(\t -> { id: t.id })
}

query count_only() {
    things.aggregate(\_ -> { n: count() })
}

query outer_j() {
    left_t.outer_join(right_t, \(l, r) -> l.k == r.k).sort(:k asc).map(\r -> { k: r.k, lv: r.lv, rv: r.rv })
}

query right_j() {
    left_t.right_join(right_t, \(l, r) -> l.k == r.k).sort(:k asc).map(\r -> { k: r.k })
}
"#;
        let cat = PgDialect.load_schema_ddl(ddl).unwrap();
        let compiled = rpcql_compiler::compile(src, &cat, &PgDialect).unwrap_or_else(|errs| {
            panic!(
                "compile failed:\n{}",
                errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n")
            )
        });
        let wrappers = emit_sql_wrappers("types_mod", &compiled.module).unwrap();
        pgrx::Spi::run(&wrappers).unwrap();

        let (raw, echo): (Option<Vec<u8>>, Option<String>) = pgrx::Spi::get_two(
            r#"SELECT raw, echo FROM rpcql.match_all_types(
                true,
                1.5,
                19.99,
                'widget',
                E'\\xdeadbeef'::bytea,
                '550e8400-e29b-41d4-a716-446655440000'::uuid,
                '2026-01-02 03:04:05'::timestamp,
                '2026-01-02 03:04:05+00'::timestamptz,
                '2026-01-02'::date,
                '03:04:05'::time,
                '1 day 2 hours'::interval,
                '{"b":2}'::jsonb,
                '10.0.0.1'::inet,
                'red',
                ARRAY['red', 'blue']::text[],
                ARRAY['550e8400-e29b-41d4-a716-446655440000'::uuid]
            )"#,
        )
        .unwrap();
        assert_eq!(raw.as_deref(), Some(&[0xde, 0xad, 0xbe, 0xef][..]));
        assert_eq!(echo.as_deref(), Some("widget"));

        // `in` list with NULL + match returns 1; all-NULL returns 0.
        let one = pgrx::Spi::get_one::<i64>(
            "SELECT count(*) FROM rpcql.with_maybe_ids(ARRAY[1, NULL]::bigint[])",
        )
        .unwrap();
        assert_eq!(one, Some(1));
        let zero = pgrx::Spi::get_one::<i64>(
            "SELECT count(*) FROM rpcql.with_maybe_ids(ARRAY[NULL, NULL]::bigint[])",
        )
        .unwrap();
        assert_eq!(zero, Some(0));

        // `count()`-only query works even when a column is dropped.
        let cnt = pgrx::Spi::get_one::<i64>("SELECT n FROM rpcql.count_only()").unwrap();
        assert_eq!(cnt, Some(1));

        let outer_cnt = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.outer_j()").unwrap();
        assert_eq!(outer_cnt, Some(3));
        let right_cnt = pgrx::Spi::get_one::<i64>("SELECT count(*) FROM rpcql.right_j()").unwrap();
        assert_eq!(right_cnt, Some(2));
    }

    #[pg_test]
    fn versioned_wrappers_coexist_and_guc_budgets_apply() {
        pgrx::Spi::run("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL);")
            .unwrap();
        pgrx::Spi::run("INSERT INTO items (name) VALUES ('one');").unwrap();

        let ddl = "CREATE TABLE items (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL);";
        let cat = PgDialect.load_schema_ddl(ddl).unwrap();

        let m1 = rpcql_compiler::compile(
            r#"import schema::items; query get_one() { items.map(\i -> { id: i.id }) }"#,
            &cat,
            &PgDialect,
        )
        .unwrap();
        let m2 = rpcql_compiler::compile(
            r#"import schema::items; query get_one() { items.map(\i -> { id: i.id, name: i.name }) }
               query spin(n: int) { var i = 0; while i < n { i = i + 1; } items.map(\x -> { id: x.id }) }"#,
            &cat,
            &PgDialect,
        )
        .unwrap();

        let h1 = m1.module.content_hash().unwrap();
        let h2 = m2.module.content_hash().unwrap();
        let s1 = format!("rpcql_{}", &h1[..12]);
        let s2 = format!("rpcql_{}", &h2[..12]);

        pgrx::Spi::run(&emit_sql_wrappers_versioned("app", &m1.module).unwrap()).unwrap();
        pgrx::Spi::run(&emit_sql_wrappers_versioned("app", &m2.module).unwrap()).unwrap();

        // Both return shapes coexist without `cannot change return type of existing function`.
        let id1 = pgrx::Spi::get_one::<i64>(&format!("SELECT id FROM \"{s1}\".get_one()")).unwrap();
        let (id2, name2): (Option<i64>, Option<String>) =
            pgrx::Spi::get_two(&format!("SELECT id, name FROM \"{s2}\".get_one()")).unwrap();
        assert_eq!(id1, Some(1));
        assert_eq!((id2, name2.as_deref()), (Some(1), Some("one")));

        // GUC budget caps script execution.
        pgrx::Spi::run("SET LOCAL rpcql.max_steps = 5;").unwrap();
        let err =
            crate::exec_inner("app", &h2, "spin", serde_json::json!([1000]), false).unwrap_err();
        assert!(err.contains("step budget"), "got: {err}");
    }

    #[pg_test]
    fn modify_insert_update_enum_default_and_dynamic_noop() {
        let ddl = r#"
CREATE TYPE ticket_status AS ENUM ('open', 'closed');

CREATE TABLE tickets (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL,
    status ticket_status NOT NULL DEFAULT 'open',
    note TEXT
);
"#;
        pgrx::Spi::run(ddl).unwrap();
        let src = r#"
import schema::tickets;

type TicketRow = { id: int, title: text, status: text, note: Maybe<text> };

modify open_ticket(title: text, note: Maybe<text>) {
    tickets.insert({ title: title, note: note }).returning(\row -> { id: row.id, status: row.status })
}

modify clone_open() {
    tickets.insert(
        tickets
            .filter(\row -> row.status == "open")
            .map(\row -> { title: row.title, status: row.status, note: row.note })
    )
}

modify close_ticket(target_id: int) {
    tickets
        .filter(\row -> row.id == target_id && row.status == "open")
        .update(\row -> row { status: "closed", note: unknown })
}

modify patch_ticket(target_id: int, new_title: Maybe<text>) {
    var updater: \TicketRow -> TicketRow = \row -> row;
    if let title = new_title {
        let prev = updater;
        updater = \row -> prev(row) { title: title };
    }
    tickets.filter(\row -> row.id == target_id).update(updater)
}
"#;
        let cat = PgDialect.load_schema_ddl(ddl).unwrap();
        let compiled = rpcql_compiler::compile(src, &cat, &PgDialect).unwrap();
        let wrappers = emit_sql_wrappers("tickets_mod", &compiled.module).unwrap();
        pgrx::Spi::run(&wrappers).unwrap();

        let (id, status): (Option<i64>, Option<String>) =
            pgrx::Spi::get_two("SELECT id, status FROM rpcql.open_ticket('bug', 'repro')")
                .unwrap();
        assert_eq!(id, Some(1));
        assert_eq!(status.as_deref(), Some("open"));

        let copied = pgrx::Spi::get_one::<i64>("SELECT rpcql.clone_open()").unwrap();
        assert_eq!(copied, Some(1));

        let noop = pgrx::Spi::get_one::<i64>("SELECT rpcql.patch_ticket(1, NULL)").unwrap();
        assert_eq!(noop, Some(0));

        let renamed =
            pgrx::Spi::get_one::<i64>("SELECT rpcql.patch_ticket(1, 'fixed bug')").unwrap();
        assert_eq!(renamed, Some(1));

        let closed = pgrx::Spi::get_one::<i64>("SELECT rpcql.close_ticket(1)").unwrap();
        assert_eq!(closed, Some(1));

        let closed_again = pgrx::Spi::get_one::<i64>("SELECT rpcql.close_ticket(1)").unwrap();
        assert_eq!(closed_again, Some(0));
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

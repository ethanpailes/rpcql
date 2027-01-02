use super::{
    PyDecoders, PyImports, decode_value_expr, emit_docstring, format_params_sig, format_py_type,
    py_ident, py_param_ident, row_class_name,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::BTreeMap;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
    decoders: &mut PyDecoders,
) -> Result<(), String> {
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Python SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json_decl = if let Some(expr) = ctx.shared_module_expr {
        format!("_RPCQL_MODULE_JSON = {expr}")
    } else {
        let module_json = ctx.module_json.ok_or_else(|| {
            "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?;
        let lit = serde_json::to_string(module_json).expect("string serialization is infallible");
        format!("_RPCQL_MODULE_JSON: str = {lit}")
    };

    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    imports.add_from("typing", "Protocol");
    if has_value_queries {
        imports.add_alias("ctypes", "_ctypes");
        imports.add_from("typing", "Any");
    }
    if !ctx.interface.queries.is_empty() || !ctx.interface.modifications.is_empty() {
        imports.add_alias("json", "_json");
    }

    let _ = writeln!(out, "{module_json_decl}\n\n");

    out.push_str(concat!(
        "class Executor(Protocol):\n",
        "    \"\"\"Satisfied by ``rpcqlsqlite.DB`` and ``rpcqlsqlite.Tx``.\"\"\"\n",
        "\n",
        "    def query_json(self, module_json: str, query: str, args_json: str) -> str: ...\n",
        "    def mod_count_json(self, module_json: str, modify: str, args_json: str) -> int: ...\n",
        "    def mod_rows_json(self, module_json: str, modify: str, args_json: str) -> str: ...\n",
        "\n",
        "\n",
    ));

    let _ = writeln!(out, "class {client_name}:");
    out.push_str(concat!(
        "    def __init__(self, executor: Executor) -> None:\n",
        "        self._executor = executor\n",
    ));

    for q in &ctx.interface.queries {
        let runtime_name = q.runtime_name();
        if let Some(rt) = &q.return_type {
            out.push('\n');
            let sig = format_params_sig(&q.params, ctx, imports)?;
            let method = py_ident(&q.name);
            let ret_ty = format_py_type(rt, ctx, imports)?;
            let _ = writeln!(out, "    def {method}({sig}) -> {ret_ty}:");
            emit_docstring(out, q.doc.as_deref(), "        ");
            let args_expr = format_args_json(&q.params, needs_json_helper);
            let _ = writeln!(out, "        _rpcql_args = {args_expr}");
            let _ = writeln!(
                out,
                "        _rpcql_raw = _rpcql_query_value_json(self._executor, _RPCQL_MODULE_JSON, {runtime_name:?}, _rpcql_args)"
            );
            out.push_str("        _rpcql_val = _json.loads(_rpcql_raw)\n");
            let decoded = decode_value_expr(rt, "_rpcql_val", ctx, imports, decoders)?;
            let _ = writeln!(out, "        return {decoded}");
            continue;
        }
        emit_rows_method(
            out,
            "query_json",
            &q.name,
            &runtime_name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
            RowCardinality::Many,
            ctx,
            imports,
            needs_json_helper,
        )?;
    }

    for m in &ctx.interface.modifications {
        let runtime_name = m.runtime_name();
        match &m.returns {
            InterfaceModReturn::Count => {
                out.push('\n');
                let sig = format_params_sig(&m.params, ctx, imports)?;
                let method = py_ident(&m.name);
                let _ = writeln!(out, "    def {method}({sig}) -> int:");
                emit_docstring(out, m.doc.as_deref(), "        ");
                let args_expr = format_args_json(&m.params, needs_json_helper);
                let _ = writeln!(out, "        _rpcql_args = {args_expr}");
                let _ = writeln!(
                    out,
                    "        return self._executor.mod_count_json(_RPCQL_MODULE_JSON, {runtime_name:?}, _rpcql_args)"
                );
            }
            InterfaceModReturn::Rows {
                fields,
                cardinality,
            } => {
                emit_rows_method(
                    out,
                    "mod_rows_json",
                    &m.name,
                    &runtime_name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    *cardinality,
                    ctx,
                    imports,
                    needs_json_helper,
                )?;
            }
        }
    }

    out.push_str("\n\n");
    if has_value_queries {
        out.push_str(concat!(
            "def _rpcql_query_value_json(\n",
            "    executor: Any, module_json: str, query: str, args_json: str\n",
            ") -> str:\n",
            "    fn = getattr(executor, \"query_value_json\", None)\n",
            "    if fn is not None:\n",
            "        return fn(module_json, query, args_json)\n",
            "    db = getattr(executor, \"_db\", executor)\n",
            "    lib = db._lib\n",
            "    with db._lock:\n",
            "        c_fn = lib.rpcql_sqlite_query_value_json\n",
            "        if c_fn.argtypes is None:\n",
            "            c_fn.argtypes = [\n",
            "                _ctypes.c_void_p,\n",
            "                _ctypes.c_void_p,\n",
            "                _ctypes.c_char_p,\n",
            "                _ctypes.c_char_p,\n",
            "                _ctypes.POINTER(_ctypes.c_void_p),\n",
            "                _ctypes.POINTER(_ctypes.c_void_p),\n",
            "            ]\n",
            "            c_fn.restype = _ctypes.c_int\n",
            "        db_ptr = db._require_open()\n",
            "        mod_ptr = db._load_module_locked(module_json)\n",
            "        val_ptr = _ctypes.c_void_p()\n",
            "        err_ptr = _ctypes.c_void_p()\n",
            "        rc = c_fn(\n",
            "            db_ptr,\n",
            "            mod_ptr,\n",
            "            query.encode(\"utf-8\"),\n",
            "            args_json.encode(\"utf-8\"),\n",
            "            _ctypes.byref(val_ptr),\n",
            "            _ctypes.byref(err_ptr),\n",
            "        )\n",
            "        if rc != 0:\n",
            "            if val_ptr.value:\n",
            "                lib.rpcql_sqlite_string_free(val_ptr)\n",
            "            msg = \"\"\n",
            "            if err_ptr.value:\n",
            "                try:\n",
            "                    msg = _ctypes.string_at(err_ptr.value).decode(\"utf-8\")\n",
            "                finally:\n",
            "                    lib.rpcql_sqlite_string_free(err_ptr)\n",
            "            err_msg = msg or \"rpcqlsqlite: unknown error\"\n",
            "            try:\n",
            "                from rpcqlsqlite import RpcqlSqliteError\n",
            "            except ImportError:\n",
            "                raise RuntimeError(err_msg) from None\n",
            "            raise RpcqlSqliteError(err_msg)\n",
            "        if not val_ptr.value:\n",
            "            return \"null\"\n",
            "        try:\n",
            "            return _ctypes.string_at(val_ptr.value).decode(\"utf-8\")\n",
            "        finally:\n",
            "            lib.rpcql_sqlite_string_free(val_ptr)\n",
            "\n\n",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_rows_method(
    out: &mut String,
    exec_method: &str,
    name: &str,
    runtime_name: &str,
    doc: Option<&str>,
    params: &[InterfaceField],
    fields: &BTreeMap<String, InterfaceType>,
    cardinality: RowCardinality,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    out.push('\n');
    let sig = format_params_sig(params, ctx, imports)?;
    let method = py_ident(name);
    let row_name = row_class_name(name);
    let ret_ty = match cardinality {
        RowCardinality::Many => format!("list[{row_name}]"),
        RowCardinality::Optional => format!("{row_name} | None"),
        RowCardinality::One => row_name.clone(),
    };
    let lead = match cardinality {
        RowCardinality::Many => "return",
        RowCardinality::Optional | RowCardinality::One => "_rpcql_out =",
    };
    let _ = writeln!(out, "    def {method}({sig}) -> {ret_ty}:");
    emit_docstring(out, doc, "        ");
    let args_expr = format_args_json(params, needs_json_helper);
    let _ = writeln!(out, "        _rpcql_args = {args_expr}");
    let _ = writeln!(
        out,
        "        _rpcql_raw = self._executor.{exec_method}(_RPCQL_MODULE_JSON, {runtime_name:?}, _rpcql_args)"
    );
    if fields.is_empty() {
        let _ = writeln!(
            out,
            "        {lead} [{row_name}() for _ in _json.loads(_rpcql_raw)]"
        );
    } else {
        let _ = writeln!(out, "        {lead} [");
        let _ = writeln!(out, "            {row_name}(");
        for (cname, cty) in fields {
            let fname = py_ident(cname);
            let expr = decode_row_field(cname, cty, ctx, imports)?;
            let _ = writeln!(out, "                {fname}={expr},");
        }
        out.push_str("            )\n");
        out.push_str("            for _rpcql_row in _json.loads(_rpcql_raw)\n");
        out.push_str("        ]\n");
    }
    match cardinality {
        RowCardinality::Many => {}
        RowCardinality::Optional => {
            out.push_str("        return _rpcql_out[0] if _rpcql_out else None\n");
        }
        RowCardinality::One => {
            let err_prefix = serde_json::to_string(&format!(
                "rpcql modify `{name}`: `one()` expected exactly 1 row, got "
            ))
            .expect("string serialization is infallible");
            out.push_str("        if len(_rpcql_out) != 1:\n");
            let _ = writeln!(
                out,
                "            raise ValueError({err_prefix} + str(len(_rpcql_out)))"
            );
            out.push_str("        return _rpcql_out[0]\n");
        }
    }
    Ok(())
}

fn format_args_json(params: &[InterfaceField], needs_json_helper: &mut bool) -> String {
    if params.is_empty() {
        return "\"[]\"".to_string();
    }
    *needs_json_helper = true;
    let items: Vec<String> = params
        .iter()
        .map(|p| format!("_to_rpcql_json({})", py_param_ident(&p.name)))
        .collect();
    format!("_json.dumps([{}])", items.join(", "))
}

fn decode_row_field(
    cname: &str,
    ty: &InterfaceType,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
) -> Result<String, String> {
    let access = format!("_rpcql_row[{cname:?}]");
    let is_blob_bytes = match ty.unwrap_maybe() {
        InterfaceType::Scalar { name } if name == "blob" => {
            ctx.config.python_sqlite_scalar("blob")? == "bytes"
        }
        _ => false,
    };
    if is_blob_bytes {
        imports.add_alias("base64", "_base64");
        if ty.is_maybe() {
            Ok(format!(
                "_base64.b64decode({access}) if {access} is not None else None"
            ))
        } else {
            Ok(format!("_base64.b64decode({access})"))
        }
    } else {
        Ok(access)
    }
}

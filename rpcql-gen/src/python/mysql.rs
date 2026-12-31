use super::{
    PyDecoders, PyImports, decode_value_expr, emit_docstring, format_params_sig, format_py_type,
    py_ident, py_param_ident, row_class_name,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
    decoders: &mut PyDecoders,
) -> Result<(), String> {
    if ctx.driver != "dbapi" {
        return Err(format!(
            "unsupported Python MySQL driver `{}` (expected `dbapi`)",
            ctx.driver
        ));
    }
    let module_json_decl = if let Some(expr) = ctx.shared_module_expr {
        format!("_RPCQL_MODULE_JSON = {expr}")
    } else {
        let module_json = ctx.module_json.ok_or_else(|| {
            "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?;
        let lit = serde_json::to_string(module_json).expect("string serialization is infallible");
        format!("_RPCQL_MODULE_JSON: str = {lit}")
    };
    for m in &ctx.interface.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            return Err(format!(
                "modify `{}` uses `.returning(...)`, but MySQL does not support INSERT/UPDATE ... RETURNING",
                m.name
            ));
        }
    }

    let has_value_queries = ctx.interface.queries.iter().any(|q| q.return_type.is_some());
    imports.add_from("collections.abc", "Sequence");
    imports.add_from("typing", "Any");
    imports.add_from("typing", "Protocol");
    imports.add_alias("rpcqlmysql", "_rpcqlmysql");
    if has_value_queries {
        imports.add_alias("base64", "_base64");
        imports.add_alias("ctypes", "_ctypes");
    }
    if !ctx.interface.queries.is_empty() || !ctx.interface.modifications.is_empty() {
        imports.add_alias("json", "_json");
    }

    let _ = writeln!(out, "{module_json_decl}\n\n");

    out.push_str("class _Cursor(Protocol):\n");
    out.push_str("    rowcount: int\n");
    if has_value_queries {
        out.push_str("    description: Sequence[Sequence[Any]] | None\n");
    }
    out.push_str(concat!(
        "\n",
        "    def execute(self, query: str, params: Any = None, /) -> Any: ...\n",
        "    def fetchall(self) -> Sequence[Sequence[Any]]: ...\n",
        "    def __enter__(self) -> _Cursor: ...\n",
        "    def __exit__(self, exc_type: Any, exc: Any, tb: Any, /) -> Any: ...\n",
        "\n",
        "\n",
        "class Connection(Protocol):\n",
        "    \"\"\"DB-API 2.0 connection using ``%s`` placeholders (e.g. ``pymysql``, ``mysqlclient``).\"\"\"\n",
        "\n",
        "    def cursor(self) -> _Cursor: ...\n",
        "\n",
        "\n",
    ));

    let _ = writeln!(out, "class {client_name}:");
    out.push_str(concat!(
        "    def __init__(self, conn: Connection) -> None:\n",
        "        self._conn = conn\n",
        "\n",
        "    def verify_schema(self) -> None:\n",
        "        \"\"\"Verify the module's referenced schema against the live MySQL database.\"\"\"\n",
        "        with self._conn.cursor() as _rpcql_cur:\n",
        "            _rpcql_cur.execute(_rpcqlmysql.introspect_sql())\n",
        "            _rpcql_cols = [\n",
        "                {\n",
        "                    \"table\": str(_rpcql_row[0]),\n",
        "                    \"column\": str(_rpcql_row[1]),\n",
        "                    \"data_type\": str(_rpcql_row[2]),\n",
        "                    \"column_type\": str(_rpcql_row[3]),\n",
        "                    \"not_null\": bool(_rpcql_row[4]),\n",
        "                }\n",
        "                for _rpcql_row in _rpcql_cur.fetchall()\n",
        "            ]\n",
        "        _rpcqlmysql.verify_schema(_RPCQL_MODULE_JSON, _rpcql_cols)\n",
    ));

    for q in &ctx.interface.queries {
        out.push('\n');
        let sig = format_params_sig(&q.params, ctx, imports)?;
        let method = py_ident(&q.name);
        if let Some(rt) = &q.return_type {
            let ret_ty = format_py_type(rt, ctx, imports)?;
            let _ = writeln!(out, "    def {method}({sig}) -> {ret_ty}:");
            emit_docstring(out, q.doc.as_deref(), "        ");
            let args_expr = format_args_json(&q.params, needs_json_helper);
            let _ = writeln!(out, "        _rpcql_args = {args_expr}");
            let runtime_name = q.runtime_name();
            let _ = writeln!(
                out,
                "        _rpcql_val = _rpcql_exec_value_query(self._conn, {:?}, {runtime_name:?}, _rpcql_args)",
                q.name
            );
            let decoded = decode_value_expr(rt, "_rpcql_val", ctx, imports, decoders)?;
            let _ = writeln!(out, "        return {decoded}");
            continue;
        }
        let row_name = row_class_name(&q.name);
        let _ = writeln!(out, "    def {method}({sig}) -> list[{row_name}]:");
        emit_docstring(out, q.doc.as_deref(), "        ");
        let args_expr = format_args_json(&q.params, needs_json_helper);
        let _ = writeln!(out, "        _rpcql_args = {args_expr}");
        let runtime_name = q.runtime_name();
        let _ = writeln!(
            out,
            "        _rpcql_sql, _rpcql_params = _rpcqlmysql.plan_query(_RPCQL_MODULE_JSON, {runtime_name:?}, _rpcql_args)"
        );
        out.push_str(concat!(
            "        with self._conn.cursor() as _rpcql_cur:\n",
            "            _rpcql_cur.execute(_rpcqlmysql.qmark_to_pyformat(_rpcql_sql), _rpcql_params)\n",
            "            _rpcql_rows = _rpcql_cur.fetchall()\n",
        ));
        if q.returns.fields.is_empty() {
            let _ = writeln!(out, "        return [{row_name}() for _ in _rpcql_rows]");
        } else {
            out.push_str("        return [\n");
            let _ = writeln!(out, "            {row_name}(");
            for (idx, (cname, cty)) in q.returns.fields.iter().enumerate() {
                let fname = py_ident(cname);
                let expr = decode_row_field(idx, cty, ctx);
                let _ = writeln!(out, "                {fname}={expr},");
            }
            out.push_str("            )\n");
            out.push_str("            for _rpcql_row in _rpcql_rows\n");
            out.push_str("        ]\n");
        }
    }

    for m in &ctx.interface.modifications {
        out.push('\n');
        let sig = format_params_sig(&m.params, ctx, imports)?;
        let method = py_ident(&m.name);
        let _ = writeln!(out, "    def {method}({sig}) -> int:");
        emit_docstring(out, m.doc.as_deref(), "        ");
        let args_expr = format_args_json(&m.params, needs_json_helper);
        let _ = writeln!(out, "        _rpcql_args = {args_expr}");
        let runtime_name = m.runtime_name();
        let _ = writeln!(
            out,
            "        _rpcql_plan = _rpcqlmysql.plan_mod(_RPCQL_MODULE_JSON, {runtime_name:?}, _rpcql_args)"
        );
        out.push_str(concat!(
            "        if _rpcql_plan is None:\n",
            "            return 0\n",
            "        _rpcql_sql, _rpcql_params = _rpcql_plan\n",
            "        with self._conn.cursor() as _rpcql_cur:\n",
            "            _rpcql_cur.execute(_rpcqlmysql.qmark_to_pyformat(_rpcql_sql), _rpcql_params)\n",
            "            return int(_rpcql_cur.rowcount)\n",
        ));
    }

    out.push_str("\n\n");
    if has_value_queries {
        out.push_str(concat!(
            "def _rpcql_plan_query_value(\n",
            "    module_json: str, query: str, args_json: str\n",
            ") -> dict[str, Any]:\n",
            "    fn = getattr(_rpcqlmysql, \"plan_query_value_json\", None)\n",
            "    if fn is not None:\n",
            "        raw = fn(module_json, query, args_json)\n",
            "        return _json.loads(raw) if isinstance(raw, str) else raw\n",
            "    planner = _rpcqlmysql._get_planner()\n",
            "    lib = planner._lib\n",
            "    with planner._lock:\n",
            "        c_fn = lib.rpcql_mysql_plan_query_value_json\n",
            "        if c_fn.argtypes is None:\n",
            "            c_fn.argtypes = [\n",
            "                _ctypes.c_void_p,\n",
            "                _ctypes.c_char_p,\n",
            "                _ctypes.c_char_p,\n",
            "                _ctypes.POINTER(_ctypes.c_void_p),\n",
            "                _ctypes.POINTER(_ctypes.c_void_p),\n",
            "            ]\n",
            "            c_fn.restype = _ctypes.c_int\n",
            "        mod_ptr = planner._load_module_locked(module_json)\n",
            "        plan_ptr = _ctypes.c_void_p()\n",
            "        err_ptr = _ctypes.c_void_p()\n",
            "        rc = c_fn(\n",
            "            mod_ptr,\n",
            "            query.encode(\"utf-8\"),\n",
            "            args_json.encode(\"utf-8\"),\n",
            "            _ctypes.byref(plan_ptr),\n",
            "            _ctypes.byref(err_ptr),\n",
            "        )\n",
            "        if rc != 0:\n",
            "            if plan_ptr.value:\n",
            "                lib.rpcql_mysql_string_free(plan_ptr)\n",
            "            msg = \"\"\n",
            "            if err_ptr.value:\n",
            "                try:\n",
            "                    msg = _ctypes.string_at(err_ptr.value).decode(\"utf-8\")\n",
            "                finally:\n",
            "                    lib.rpcql_mysql_string_free(err_ptr)\n",
            "            raise _rpcqlmysql.RpcqlMysqlError(msg or \"rpcqlmysql: unknown error\")\n",
            "        try:\n",
            "            raw = _ctypes.string_at(plan_ptr.value).decode(\"utf-8\") if plan_ptr.value else \"\"\n",
            "        finally:\n",
            "            if plan_ptr.value:\n",
            "                lib.rpcql_mysql_string_free(plan_ptr)\n",
            "    return _json.loads(raw)\n",
            "\n\n",
            "def _rpcql_decode_mysql_params(raw_params: list[dict[str, Any]]) -> list[Any]:\n",
            "    params: list[Any] = []\n",
            "    for item in raw_params:\n",
            "        kind = item[\"kind\"]\n",
            "        if kind == \"null\":\n",
            "            params.append(None)\n",
            "        elif kind == \"blob\":\n",
            "            params.append(_base64.b64decode(item[\"value\"]))\n",
            "        else:\n",
            "            params.append(item[\"value\"])\n",
            "    return params\n",
            "\n\n",
            "def _rpcql_splice_template(tpl: Any, slots: list[Any]) -> Any:\n",
            "    if isinstance(tpl, dict):\n",
            "        if len(tpl) == 1 and \"$rpcql_rel\" in tpl:\n",
            "            idx = tpl[\"$rpcql_rel\"]\n",
            "            if isinstance(idx, int) and not isinstance(idx, bool) and 0 <= idx < len(slots):\n",
            "                return slots[idx]\n",
            "        return {k: _rpcql_splice_template(v, slots) for k, v in tpl.items()}\n",
            "    if isinstance(tpl, list):\n",
            "        return [_rpcql_splice_template(item, slots) for item in tpl]\n",
            "    return tpl\n",
            "\n\n",
            "def _rpcql_exec_value_query(\n",
            "    conn: Connection, query_name: str, runtime_name: str, args_json: str\n",
            ") -> Any:\n",
            "    plan = _rpcql_plan_query_value(_RPCQL_MODULE_JSON, runtime_name, args_json)\n",
            "    slots: list[Any] = []\n",
            "    if plan[\"queries\"]:\n",
            "        with conn.cursor() as cur:\n",
            "            for slot in plan[\"queries\"]:\n",
            "                sq = slot[\"sql\"]\n",
            "                params = _rpcql_decode_mysql_params(sq[\"params\"])\n",
            "                cur.execute(_rpcqlmysql.qmark_to_pyformat(sq[\"sql\"]), params)\n",
            "                cols = [col[0] for col in (cur.description or ())]\n",
            "                rows = [dict(zip(cols, row)) for row in cur.fetchall()]\n",
            "                card = slot[\"cardinality\"]\n",
            "                if card == \"many\":\n",
            "                    slots.append(rows)\n",
            "                elif card == \"optional\":\n",
            "                    slots.append(rows[0] if rows else None)\n",
            "                elif card == \"one\":\n",
            "                    if len(rows) != 1:\n",
            "                        raise ValueError(\n",
            "                            f\"query `{query_name}`: `one()` expected exactly 1 row, got {len(rows)}\"\n",
            "                        )\n",
            "                    slots.append(rows[0])\n",
            "                else:\n",
            "                    raise ValueError(\n",
            "                        f\"query `{query_name}`: unknown cardinality {card!r}\"\n",
            "                    )\n",
            "    return _rpcql_splice_template(plan[\"template\"], slots)\n",
            "\n\n",
        ));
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

fn decode_row_field(idx: usize, ty: &InterfaceType, ctx: &GenContext<'_>) -> String {
    let access = format!("_rpcql_row[{idx}]");
    let nullable = ty.is_maybe();
    let InterfaceType::Scalar { name } = ty.unwrap_maybe() else {
        return access;
    };
    let mapped = ctx.config.python_mysql_scalar(&ctx.interface.dialect, name);
    match (name.as_str(), mapped, nullable) {
        ("bool", "bool", false) => format!("bool({access})"),
        ("bool", "bool", true) => format!("bool({access}) if {access} is not None else None"),
        ("blob", "bytes", false) => format!("bytes({access})"),
        ("blob", "bytes", true) => format!("bytes({access}) if {access} is not None else None"),
        _ => access,
    }
}

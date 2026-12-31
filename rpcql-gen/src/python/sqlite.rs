use super::{
    PyImports, emit_docstring, format_params_sig, py_ident, py_param_ident, row_class_name,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceField, InterfaceModReturn, InterfaceType};
use std::collections::BTreeMap;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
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

    imports.add_from("typing", "Protocol");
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
        emit_rows_method(
            out,
            "query_json",
            &q.name,
            &runtime_name,
            q.doc.as_deref(),
            &q.params,
            &q.returns.fields,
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
            InterfaceModReturn::Rows { fields } => {
                emit_rows_method(
                    out,
                    "mod_rows_json",
                    &m.name,
                    &runtime_name,
                    m.doc.as_deref(),
                    &m.params,
                    fields,
                    ctx,
                    imports,
                    needs_json_helper,
                )?;
            }
        }
    }

    out.push_str("\n\n");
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
    ctx: &GenContext<'_>,
    imports: &mut PyImports,
    needs_json_helper: &mut bool,
) -> Result<(), String> {
    out.push('\n');
    let sig = format_params_sig(params, ctx, imports)?;
    let method = py_ident(name);
    let row_name = row_class_name(name);
    let _ = writeln!(out, "    def {method}({sig}) -> list[{row_name}]:");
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
            "        return [{row_name}() for _ in _json.loads(_rpcql_raw)]"
        );
    } else {
        out.push_str("        return [\n");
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

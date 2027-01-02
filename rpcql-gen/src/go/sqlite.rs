use super::{
    emit_decode_stmt, emit_doc, format_go_type, format_params_sig, go_string_literal,
    row_struct_name, to_camel_case, to_pascal_case, DecodeHelpers,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceModReturn, InterfaceType, RowCardinality};
use std::collections::BTreeSet;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    helpers: &mut DecodeHelpers,
) -> Result<(), String> {
    if ctx.driver != "rpcql-sqlite" {
        return Err(format!(
            "unsupported Go SQLite driver `{}` (expected `rpcql-sqlite`)",
            ctx.driver
        ));
    }
    let module_json_rhs = if let Some(expr) = ctx.shared_module_expr {
        if expr.starts_with("rpcqlmodule.")
            && let Some(prefix) = ctx.go_import_prefix
        {
            imports.insert(format!("{}/rpcqlmodule", prefix.trim_end_matches('/')));
        }
        expr.to_string()
    } else {
        let module_json = ctx.module_json.ok_or_else(|| {
            "SQLite code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?;
        go_string_literal(module_json)
    };

    imports.insert("encoding/json".to_string());
    let _ = writeln!(out, "const rpcqlModuleJSON = {module_json_rhs}\n");

    let has_value_queries = ctx
        .interface
        .queries
        .iter()
        .any(|q| q.return_type.is_some());

    out.push_str(
        "// Executor is satisfied by *rpcqlsqlite.DB and *rpcqlsqlite.Tx.\n\
type Executor interface {\n\
\tQueryJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error)\n",
    );
    if has_value_queries {
        out.push_str("\tQueryValueJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error)\n");
    }
    out.push_str(
        "\tModCountJSON(moduleJSON, modify string, argsJSON []byte) (int64, error)\n\
\tModRowsJSON(moduleJSON, modify string, argsJSON []byte) ([]byte, error)\n\
}\n\n",
    );

    let _ = writeln!(
        out,
        "type {client_name} struct {{\n\texec Executor\n}}\n\n\
func New{client_name}(exec Executor) *{client_name} {{\n\treturn &{client_name}{{exec: exec}}\n}}\n"
    );

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "");
        let sig = format_params_sig(&q.params, ctx, imports, false)?;
        let method = to_pascal_case(&q.name);
        let args_list: Vec<String> = q.params.iter().map(|p| to_camel_case(&p.name)).collect();
        if let Some(rt) = &q.return_type {
            if matches!(rt, InterfaceType::Unit) {
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) error {{",
                    sig.join(", ")
                );
                let _ = writeln!(out, "\targs, err := json.Marshal([]any{{{}}})", args_list.join(", "));
                out.push_str("\tif err != nil {\n\t\treturn err\n\t}\n");
                let _ = writeln!(
                    out,
                    "\t_, err = c.exec.QueryValueJSON(rpcqlModuleJSON, {:?}, args)\n\treturn err\n}}\n",
                    q.runtime_name()
                );
            } else {
                let ret_ty = format_go_type(rt, false, ctx, imports)?;
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) (_zero {ret_ty}, err error) {{",
                    sig.join(", ")
                );
                let _ = writeln!(out, "\targs, err := json.Marshal([]any{{{}}})", args_list.join(", "));
                out.push_str("\tif err != nil {\n\t\treturn _zero, err\n\t}\n");
                let _ = writeln!(
                    out,
                    "\traw, err := c.exec.QueryValueJSON(rpcqlModuleJSON, {:?}, args)",
                    q.runtime_name()
                );
                out.push_str("\tif err != nil {\n\t\treturn _zero, err\n\t}\n");
                let mut counter = 0usize;
                emit_decode_stmt(
                    out,
                    "\t",
                    "raw",
                    "out",
                    rt,
                    "_zero",
                    ctx,
                    imports,
                    helpers,
                    &mut counter,
                )?;
                out.push_str("\treturn out, nil\n}\n\n");
            }
            continue;
        }
        let row_name = row_struct_name(&q.name);
        let _ = writeln!(
            out,
            "func (c *{client_name}) {method}({}) ([]{row_name}, error) {{",
            sig.join(", ")
        );
        let _ = writeln!(out, "\targs, err := json.Marshal([]any{{{}}})", args_list.join(", "));
        out.push_str("\tif err != nil {\n\t\treturn nil, err\n\t}\n");
        let _ = writeln!(
            out,
            "\traw, err := c.exec.QueryJSON(rpcqlModuleJSON, {:?}, args)",
            q.runtime_name()
        );
        out.push_str("\tif err != nil {\n\t\treturn nil, err\n\t}\n");
        let _ = writeln!(out, "\tout := []{row_name}{{}}");
        out.push_str("\tif err := json.Unmarshal(raw, &out); err != nil {\n\t\treturn nil, err\n\t}\n\treturn out, nil\n}\n\n");
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "");
        let sig = format_params_sig(&m.params, ctx, imports, false)?;
        let method = to_pascal_case(&m.name);
        let args_list: Vec<String> = m.params.iter().map(|p| to_camel_case(&p.name)).collect();
        match &m.returns {
            InterfaceModReturn::Count => {
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) (int64, error) {{",
                    sig.join(", ")
                );
                let _ = writeln!(
                    out,
                    "\targs, err := json.Marshal([]any{{{}}})",
                    args_list.join(", ")
                );
                out.push_str("\tif err != nil {\n\t\treturn 0, err\n\t}\n");
                let _ = writeln!(
                    out,
                    "\treturn c.exec.ModCountJSON(rpcqlModuleJSON, {:?}, args)\n}}\n",
                    m.runtime_name()
                );
            }
            InterfaceModReturn::Rows { cardinality, .. } => {
                let row_name = row_struct_name(&m.name);
                let (ret_sig, err_ret) = match cardinality {
                    RowCardinality::Many => (format!("([]{row_name}, error)"), "nil"),
                    RowCardinality::Optional => (format!("(*{row_name}, error)"), "nil"),
                    RowCardinality::One => {
                        imports.insert("fmt".to_string());
                        (format!("(_zero {row_name}, err error)"), "_zero")
                    }
                };
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) {ret_sig} {{",
                    sig.join(", ")
                );
                let _ = writeln!(
                    out,
                    "\targs, err := json.Marshal([]any{{{}}})",
                    args_list.join(", ")
                );
                let _ = writeln!(out, "\tif err != nil {{\n\t\treturn {err_ret}, err\n\t}}");
                let _ = writeln!(
                    out,
                    "\traw, err := c.exec.ModRowsJSON(rpcqlModuleJSON, {:?}, args)",
                    m.runtime_name()
                );
                let _ = writeln!(out, "\tif err != nil {{\n\t\treturn {err_ret}, err\n\t}}");
                let _ = writeln!(out, "\tout := []{row_name}{{}}");
                let _ = writeln!(
                    out,
                    "\tif err := json.Unmarshal(raw, &out); err != nil {{\n\t\treturn {err_ret}, err\n\t}}"
                );
                match cardinality {
                    RowCardinality::Many => {
                        out.push_str("\treturn out, nil\n}\n\n");
                    }
                    RowCardinality::Optional => {
                        out.push_str("\tif len(out) == 0 {\n\t\treturn nil, nil\n\t}\n\treturn &out[0], nil\n}\n\n");
                    }
                    RowCardinality::One => {
                        let name_lit = serde_json::to_string(&m.name)
                            .expect("string serialization is infallible");
                        let _ = writeln!(
                            out,
                            "\tif len(out) != 1 {{\n\t\treturn _zero, fmt.Errorf(\"rpcql modify %q: `one()` expected exactly 1 row, got %d\", {name_lit}, len(out))\n\t}}\n\treturn out[0], nil\n}}\n"
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

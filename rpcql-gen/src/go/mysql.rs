use super::{
    emit_doc, format_params_sig, go_string_literal, row_struct_name, to_camel_case, to_pascal_case,
};
use crate::backend::GenContext;
use crate::interface::InterfaceModReturn;
use std::collections::BTreeSet;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
) -> Result<(), String> {
    if ctx.driver != "database-sql" {
        return Err(format!(
            "unsupported Go MySQL driver `{}` (expected `database-sql`)",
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
            "MySQL code generation requires the compiled `.rpcqlc` module (pass `--module-in <file>` when using `--interface-json`)"
                .to_string()
        })?;
        go_string_literal(module_json)
    };
    for m in &ctx.interface.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            return Err(format!(
                "modify `{}` uses `.returning(...)`, but MySQL does not support INSERT/UPDATE ... RETURNING",
                m.name
            ));
        }
    }

    imports.insert("context".to_string());
    imports.insert("database/sql".to_string());
    imports.insert("github.com/rpcql/rpcql/go/rpcqlmysql".to_string());
    if !ctx.interface.queries.is_empty() || !ctx.interface.modifications.is_empty() {
        imports.insert("encoding/json".to_string());
    }

    let _ = writeln!(out, "const rpcqlModuleJSON = {module_json_rhs}\n");

    out.push_str(concat!(
        "// DBTX is satisfied by *sql.DB, *sql.Conn, and *sql.Tx.\n",
        "type DBTX interface {\n",
        "\tQueryContext(ctx context.Context, query string, args ...any) (*sql.Rows, error)\n",
        "\tExecContext(ctx context.Context, query string, args ...any) (sql.Result, error)\n",
        "}\n\n",
    ));

    let _ = writeln!(
        out,
        concat!(
            "type {client_name} struct {{\n",
            "\tdb DBTX\n",
            "}}\n\n",
            "func New{client_name}(db DBTX) *{client_name} {{\n",
            "\treturn &{client_name}{{db: db}}\n",
            "}}\n\n",
            "// VerifySchema checks the module's referenced schema against the live MySQL database.\n",
            "func (c *{client_name}) VerifySchema(ctx context.Context) error {{\n",
            "\trows, err := c.db.QueryContext(ctx, rpcqlmysql.IntrospectSQL())\n",
            "\tif err != nil {{\n",
            "\t\treturn err\n",
            "\t}}\n",
            "\tdefer rows.Close()\n",
            "\tcols := []rpcqlmysql.ColumnInfo{{}}\n",
            "\tfor rows.Next() {{\n",
            "\t\tvar col rpcqlmysql.ColumnInfo\n",
            "\t\tif err := rows.Scan(&col.Table, &col.Column, &col.DataType, &col.ColumnType, &col.NotNull); err != nil {{\n",
            "\t\t\treturn err\n",
            "\t\t}}\n",
            "\t\tcols = append(cols, col)\n",
            "\t}}\n",
            "\tif err := rows.Err(); err != nil {{\n",
            "\t\treturn err\n",
            "\t}}\n",
            "\treturn rpcqlmysql.DefaultPlanner().VerifySchema(rpcqlModuleJSON, cols)\n",
            "}}\n",
        ),
        client_name = client_name
    );

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "");
        let sig = format_params_sig(&q.params, ctx, imports, true)?;
        let row_name = row_struct_name(&q.name);
        let method = to_pascal_case(&q.name);
        let args_list: Vec<String> = q.params.iter().map(|p| to_camel_case(&p.name)).collect();
        let _ = writeln!(
            out,
            "func (c *{client_name}) {method}({}) ([]{row_name}, error) {{",
            sig.join(", ")
        );
        let _ = writeln!(
            out,
            "\targs, err := json.Marshal([]any{{{}}})",
            args_list.join(", ")
        );
        out.push_str("\tif err != nil {\n\t\treturn nil, err\n\t}\n");
        let _ = writeln!(
            out,
            "\t_sql, _params, err := rpcqlmysql.DefaultPlanner().PlanQuery(rpcqlModuleJSON, {:?}, args)",
            q.runtime_name()
        );
        out.push_str("\tif err != nil {\n\t\treturn nil, err\n\t}\n");
        out.push_str("\trows, err := c.db.QueryContext(ctx, _sql, _params...)\n");
        out.push_str("\tif err != nil {\n\t\treturn nil, err\n\t}\n");
        out.push_str("\tdefer rows.Close()\n");
        let _ = writeln!(out, "\tout := []{row_name}{{}}");
        out.push_str("\tfor rows.Next() {\n");
        let _ = writeln!(out, "\t\tvar row {row_name}");
        let scan_targets: Vec<String> = q
            .returns
            .fields
            .keys()
            .map(|cname| format!("&row.{}", to_pascal_case(cname)))
            .collect();
        let _ = writeln!(
            out,
            "\t\tif err := rows.Scan({}); err != nil {{",
            scan_targets.join(", ")
        );
        out.push_str("\t\t\treturn nil, err\n\t\t}\n");
        out.push_str("\t\tout = append(out, row)\n\t}\n");
        out.push_str("\tif err := rows.Err(); err != nil {\n\t\treturn nil, err\n\t}\n");
        out.push_str("\treturn out, nil\n}\n\n");
    }

    for m in &ctx.interface.modifications {
        emit_doc(out, m.doc.as_deref(), "");
        let sig = format_params_sig(&m.params, ctx, imports, true)?;
        let method = to_pascal_case(&m.name);
        let args_list: Vec<String> = m.params.iter().map(|p| to_camel_case(&p.name)).collect();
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
            "\t_sql, _params, _ok, err := rpcqlmysql.DefaultPlanner().PlanMod(rpcqlModuleJSON, {:?}, args)",
            m.runtime_name()
        );
        out.push_str("\tif err != nil {\n\t\treturn 0, err\n\t}\n");
        out.push_str("\tif !_ok {\n\t\treturn 0, nil\n\t}\n");
        out.push_str("\t_res, err := c.db.ExecContext(ctx, _sql, _params...)\n");
        out.push_str("\tif err != nil {\n\t\treturn 0, err\n\t}\n");
        out.push_str("\treturn _res.RowsAffected()\n}\n\n");
    }

    Ok(())
}

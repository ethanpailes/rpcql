use super::{
    emit_decode_stmt, emit_doc, format_go_type, format_params_sig, go_string_literal,
    row_struct_name, to_camel_case, to_pascal_case, DecodeHelpers,
};
use crate::backend::GenContext;
use crate::interface::{InterfaceModReturn, InterfaceType};
use std::collections::BTreeSet;
use std::fmt::Write;

pub(super) fn emit_client(
    out: &mut String,
    client_name: &str,
    ctx: &GenContext<'_>,
    imports: &mut BTreeSet<String>,
    helpers: &mut DecodeHelpers,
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

    let has_value_queries = ctx
        .interface
        .queries
        .iter()
        .any(|q| q.return_type.is_some());

    for q in &ctx.interface.queries {
        emit_doc(out, q.doc.as_deref(), "");
        let sig = format_params_sig(&q.params, ctx, imports, true)?;
        let method = to_pascal_case(&q.name);
        let args_list: Vec<String> = q.params.iter().map(|p| to_camel_case(&p.name)).collect();
        if let Some(rt) = &q.return_type {
            if matches!(rt, InterfaceType::Unit) {
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) error {{",
                    sig.join(", ")
                );
                let _ = writeln!(
                    out,
                    "\targs, err := json.Marshal([]any{{{}}})",
                    args_list.join(", ")
                );
                out.push_str("\tif err != nil {\n\t\treturn err\n\t}\n");
                let _ = writeln!(
                    out,
                    "\t_, err = c.rpcqlExecValue(ctx, {:?}, args)\n\treturn err\n}}\n",
                    q.runtime_name()
                );
            } else {
                let ret_ty = format_go_type(rt, false, ctx, imports)?;
                let _ = writeln!(
                    out,
                    "func (c *{client_name}) {method}({}) (_zero {ret_ty}, err error) {{",
                    sig.join(", ")
                );
                let _ = writeln!(
                    out,
                    "\targs, err := json.Marshal([]any{{{}}})",
                    args_list.join(", ")
                );
                out.push_str("\tif err != nil {\n\t\treturn _zero, err\n\t}\n");
                let _ = writeln!(
                    out,
                    "\traw, err := c.rpcqlExecValue(ctx, {:?}, args)",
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

    if has_value_queries {
        emit_value_helpers(out, client_name, imports);
    }

    Ok(())
}

fn emit_value_helpers(out: &mut String, client_name: &str, imports: &mut BTreeSet<String>) {
    imports.insert("bytes".to_string());
    imports.insert("encoding/base64".to_string());
    imports.insert("encoding/json".to_string());
    imports.insert("fmt".to_string());
    imports.insert("strings".to_string());

    let _ = writeln!(
        out,
        concat!(
            "type rpcqlMysqlWireParam struct {{\n",
            "\tKind  string          `json:\"kind\"`\n",
            "\tValue json.RawMessage `json:\"value\"`\n",
            "}}\n\n",
            "type rpcqlMysqlWireSQL struct {{\n",
            "\tSQL    string                `json:\"sql\"`\n",
            "\tParams []rpcqlMysqlWireParam `json:\"params\"`\n",
            "}}\n\n",
            "type rpcqlMysqlWireSlot struct {{\n",
            "\tSQL         rpcqlMysqlWireSQL `json:\"sql\"`\n",
            "\tCardinality string            `json:\"cardinality\"`\n",
            "}}\n\n",
            "type rpcqlMysqlValuePlan struct {{\n",
            "\tQueries  []rpcqlMysqlWireSlot `json:\"queries\"`\n",
            "\tTemplate any                  `json:\"template\"`\n",
            "}}\n\n",
            "func (c *{client_name}) rpcqlExecValue(ctx context.Context, query string, args []byte) (json.RawMessage, error) {{\n",
            "\tplanRaw, err := rpcqlmysql.DefaultPlanner().PlanQueryValueJSON(rpcqlModuleJSON, query, args)\n",
            "\tif err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\tdec := json.NewDecoder(bytes.NewReader(planRaw))\n",
            "\tdec.UseNumber()\n",
            "\tvar plan rpcqlMysqlValuePlan\n",
            "\tif err := dec.Decode(&plan); err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\tslots := make([]any, len(plan.Queries))\n",
            "\tfor i, slot := range plan.Queries {{\n",
            "\t\tparams, err := rpcqlDecodeMysqlParams(slot.SQL.Params)\n",
            "\t\tif err != nil {{\n",
            "\t\t\treturn nil, err\n",
            "\t\t}}\n",
            "\t\trows, err := c.db.QueryContext(ctx, slot.SQL.SQL, params...)\n",
            "\t\tif err != nil {{\n",
            "\t\t\treturn nil, err\n",
            "\t\t}}\n",
            "\t\tscanned, err := rpcqlScanMysqlRows(rows)\n",
            "\t\trows.Close()\n",
            "\t\tif err != nil {{\n",
            "\t\t\treturn nil, err\n",
            "\t\t}}\n",
            "\t\tswitch slot.Cardinality {{\n",
            "\t\tcase \"many\":\n",
            "\t\t\tslots[i] = scanned\n",
            "\t\tcase \"optional\":\n",
            "\t\t\tif len(scanned) == 0 {{\n",
            "\t\t\t\tslots[i] = nil\n",
            "\t\t\t}} else {{\n",
            "\t\t\t\tslots[i] = scanned[0]\n",
            "\t\t\t}}\n",
            "\t\tcase \"one\":\n",
            "\t\t\tif len(scanned) != 1 {{\n",
            "\t\t\t\treturn nil, fmt.Errorf(\"query %q: `one()` expected exactly 1 row, got %d\", query, len(scanned))\n",
            "\t\t\t}}\n",
            "\t\t\tslots[i] = scanned[0]\n",
            "\t\tdefault:\n",
            "\t\t\treturn nil, fmt.Errorf(\"query %q: unknown cardinality %q\", query, slot.Cardinality)\n",
            "\t\t}}\n",
            "\t}}\n",
            "\tspliced, err := rpcqlSpliceTemplate(plan.Template, slots)\n",
            "\tif err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\treturn json.Marshal(spliced)\n",
            "}}\n\n",
            "func rpcqlDecodeMysqlParams(wire []rpcqlMysqlWireParam) ([]any, error) {{\n",
            "\tparams := make([]any, len(wire))\n",
            "\tfor i, p := range wire {{\n",
            "\t\tswitch p.Kind {{\n",
            "\t\tcase \"null\":\n",
            "\t\t\tparams[i] = nil\n",
            "\t\tcase \"bool\":\n",
            "\t\t\tvar val bool\n",
            "\t\t\tif err := json.Unmarshal(p.Value, &val); err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tparams[i] = val\n",
            "\t\tcase \"int\":\n",
            "\t\t\tvar val int64\n",
            "\t\t\tif err := json.Unmarshal(p.Value, &val); err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tparams[i] = val\n",
            "\t\tcase \"float8\":\n",
            "\t\t\tvar val float64\n",
            "\t\t\tif err := json.Unmarshal(p.Value, &val); err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tparams[i] = val\n",
            "\t\tcase \"blob\":\n",
            "\t\t\tvar b64 string\n",
            "\t\t\tif err := json.Unmarshal(p.Value, &b64); err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tdecoded, err := base64.StdEncoding.DecodeString(b64)\n",
            "\t\t\tif err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tparams[i] = decoded\n",
            "\t\tdefault:\n",
            "\t\t\tvar val string\n",
            "\t\t\tif err := json.Unmarshal(p.Value, &val); err != nil {{\n",
            "\t\t\t\treturn nil, fmt.Errorf(\"rpcql: decode mysql param %q: %w\", p.Kind, err)\n",
            "\t\t\t}}\n",
            "\t\t\tparams[i] = val\n",
            "\t\t}}\n",
            "\t}}\n",
            "\treturn params, nil\n",
            "}}\n\n",
            "func rpcqlScanMysqlRows(rows *sql.Rows) ([]any, error) {{\n",
            "\tcols, err := rows.Columns()\n",
            "\tif err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\tcolTypes, err := rows.ColumnTypes()\n",
            "\tif err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\tisBinary := make([]bool, len(cols))\n",
            "\tfor i, ct := range colTypes {{\n",
            "\t\tdt := strings.ToUpper(ct.DatabaseTypeName())\n",
            "\t\tisBinary[i] = strings.Contains(dt, \"BLOB\") || strings.Contains(dt, \"BINARY\")\n",
            "\t}}\n",
            "\tout := make([]any, 0)\n",
            "\tfor rows.Next() {{\n",
            "\t\tvals := make([]any, len(cols))\n",
            "\t\tptrs := make([]any, len(cols))\n",
            "\t\tfor i := range vals {{\n",
            "\t\t\tptrs[i] = &vals[i]\n",
            "\t\t}}\n",
            "\t\tif err := rows.Scan(ptrs...); err != nil {{\n",
            "\t\t\treturn nil, err\n",
            "\t\t}}\n",
            "\t\tobj := make(map[string]any, len(cols))\n",
            "\t\tfor i, name := range cols {{\n",
            "\t\t\tif b, ok := vals[i].([]byte); ok {{\n",
            "\t\t\t\tif isBinary[i] {{\n",
            "\t\t\t\t\tcp := make([]byte, len(b))\n",
            "\t\t\t\t\tcopy(cp, b)\n",
            "\t\t\t\t\tobj[name] = cp\n",
            "\t\t\t\t}} else {{\n",
            "\t\t\t\t\tobj[name] = string(b)\n",
            "\t\t\t\t}}\n",
            "\t\t\t}} else {{\n",
            "\t\t\t\tobj[name] = vals[i]\n",
            "\t\t\t}}\n",
            "\t\t}}\n",
            "\t\tout = append(out, obj)\n",
            "\t}}\n",
            "\tif err := rows.Err(); err != nil {{\n",
            "\t\treturn nil, err\n",
            "\t}}\n",
            "\treturn out, nil\n",
            "}}\n\n",
            "func rpcqlSpliceTemplate(node any, slots []any) (any, error) {{\n",
            "\tswitch v := node.(type) {{\n",
            "\tcase map[string]any:\n",
            "\t\tif len(v) == 1 {{\n",
            "\t\t\tif rawIdx, ok := v[\"$rpcql_rel\"]; ok {{\n",
            "\t\t\t\tvar idx int\n",
            "\t\t\t\tswitch n := rawIdx.(type) {{\n",
            "\t\t\t\tcase json.Number:\n",
            "\t\t\t\t\tiv, err := n.Int64()\n",
            "\t\t\t\t\tif err != nil {{\n",
            "\t\t\t\t\t\treturn nil, fmt.Errorf(\"rpcql: invalid $rpcql_rel index %v: %w\", rawIdx, err)\n",
            "\t\t\t\t\t}}\n",
            "\t\t\t\t\tidx = int(iv)\n",
            "\t\t\t\tcase float64:\n",
            "\t\t\t\t\tidx = int(n)\n",
            "\t\t\t\t\tif float64(idx) != n {{\n",
            "\t\t\t\t\t\treturn nil, fmt.Errorf(\"rpcql: invalid $rpcql_rel index %v\", rawIdx)\n",
            "\t\t\t\t\t}}\n",
            "\t\t\t\tdefault:\n",
            "\t\t\t\t\treturn nil, fmt.Errorf(\"rpcql: invalid $rpcql_rel index %v\", rawIdx)\n",
            "\t\t\t\t}}\n",
            "\t\t\t\tif idx < 0 || idx >= len(slots) {{\n",
            "\t\t\t\t\treturn nil, fmt.Errorf(\"rpcql: $rpcql_rel index %d out of range\", idx)\n",
            "\t\t\t\t}}\n",
            "\t\t\t\treturn slots[idx], nil\n",
            "\t\t\t}}\n",
            "\t\t}}\n",
            "\t\tout := make(map[string]any, len(v))\n",
            "\t\tfor k, val := range v {{\n",
            "\t\t\tspliced, err := rpcqlSpliceTemplate(val, slots)\n",
            "\t\t\tif err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tout[k] = spliced\n",
            "\t\t}}\n",
            "\t\treturn out, nil\n",
            "\tcase []any:\n",
            "\t\tout := make([]any, len(v))\n",
            "\t\tfor i, item := range v {{\n",
            "\t\t\tspliced, err := rpcqlSpliceTemplate(item, slots)\n",
            "\t\t\tif err != nil {{\n",
            "\t\t\t\treturn nil, err\n",
            "\t\t\t}}\n",
            "\t\t\tout[i] = spliced\n",
            "\t\t}}\n",
            "\t\treturn out, nil\n",
            "\tdefault:\n",
            "\t\treturn node, nil\n",
            "\t}}\n",
            "}}\n",
        ),
        client_name = client_name
    );
}

use rpcql_core::{
    AggKind, AssertKind, Backend, BackendRegistry, BinOp, BlockIr, BuiltinFn, Capabilities,
    CaptureIr, CaptureKind, Catalog, CompiledModule, CompiledSeedTable, CompiledTest,
    CompiledTestCase, CompiledTestDb, CompiledTestPlan, CompiledTestSuite, Dialect, DialectInfo,
    EnumDef, EnumId, ExplainRequest, ExprIr, ExprIrKind, FnId,
    FnSig, InterfaceEnum, InterfaceField, InterfaceMod, InterfaceModReturn, InterfaceQuery,
    InterfaceRecordType, InterfaceSchema, InterfaceStruct, InterfaceType, InterfaceVariant,
    InterfaceVariantKind, JoinKind, LineIndex, Literal, LocalDef, LocalId, ModExistsFilter, ModId,
    ModPlan, ModPlanKind, ModUpdateFrom, MockDialect, NamedFnSig, OnConflictAction,
    OnConflictClause, ParamShape, ParamValue, PathStep, PatternIr, QueryCallbackIr, QueryId,
    QueryParamIr, RecordType, RelGraph, RelId, RelNode, RelNodeKind, ReturningClause,
    RowCardinality, RowId, RowLock, RowLockMode, RowLockWait, ScalarIr, ScalarIrKind, ScalarType,
    ScalarTypeInfo, SchemaMismatch, SchemaMismatchError, ScriptFn, ScriptMod, ScriptQuery,
    SetOpKind, SortDir, SortKeyIr, Span, Spanned, StmtIr, StructDef, StructId,
    TableSchema, TestCaseOutcome, TestSummary, Type, UnOp, UnknownsOrder, WindowFnKind,
    WindowFrame, WindowFrameBound, WindowFrameMode, BACKEND_PROTOCOL_VERSION, FORMAT_VERSION,
    compute_needed_cols, expand_record, find_ddl_symbol_span, load_catalog_from_ddl_files,
    load_catalog_from_json, load_catalog_from_json_file, qualify_name, sha256_hex,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

fn rec_type(fields: &[(&str, Type)]) -> Type {
    let map = fields
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    Type::Record(RecordType::new(map))
}

fn col(row: u32, field: &str, ty: Type) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(row),
            field: field.to_string(),
        },
        ty,
    }
}

fn row_expr(row: u32, ty: Type) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Row(RowId(row)),
        ty,
    }
}

fn lit_int(n: i64) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Literal(Literal::Int(n)),
        ty: Type::int(),
    }
}

fn lit_bool(b: bool) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Literal(Literal::Bool(b)),
        ty: Type::bool(),
    }
}

fn rec_lit(items: Vec<(&str, ScalarIr)>) -> ScalarIr {
    let fields = items
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.ty.clone()))
        .collect();
    ScalarIr {
        kind: ScalarIrKind::RecordLit(
            items
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        ),
        ty: Type::Record(RecordType::new(fields)),
    }
}

fn eq_expr(left: ScalarIr, right: ScalarIr) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Binary {
            op: BinOp::Eq,
            left: Box::new(left),
            right: Box::new(right),
        },
        ty: Type::bool(),
    }
}

fn cols_set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn make_table(name: &str, cols: &[(&str, Type)]) -> TableSchema {
    let map = cols
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    TableSchema::new(name, map)
}

fn make_catalog(tables: Vec<TableSchema>) -> Catalog {
    let mut cat = Catalog::new();
    for t in tables {
        cat.add_table(t);
    }
    cat
}

fn empty_module() -> CompiledModule {
    CompiledModule {
        format_version: FORMAT_VERSION,
        dialect: "mock".to_string(),
        schema: Catalog::new(),
        referenced_schema: Catalog::new(),
        structs: vec![],
        enums: vec![],
        functions: vec![],
        queries: vec![],
        modifications: vec![],
    }
}

fn dummy_block(ty: Type) -> BlockIr {
    BlockIr {
        stmts: vec![],
        tail: None,
        ty,
    }
}

fn sample_query(id: u32, name: &str) -> ScriptQuery {
    ScriptQuery {
        id: QueryId(id),
        module: vec![],
        name: name.to_string(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::rel(rec_type(&[("id", Type::int())])),
        body: dummy_block(Type::rel(rec_type(&[("id", Type::int())]))),
        locals: vec![],
        uses_row_locking: false,
    }
}

struct StubBackend {
    name: &'static str,
    tag: &'static str,
    dialect: MockDialect,
}

impl StubBackend {
    fn new(name: &'static str, tag: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            tag,
            dialect: MockDialect,
        })
    }
}

impl Backend for StubBackend {
    fn name(&self) -> &str {
        self.name
    }

    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn run_tests(
        &self,
        _plan: &CompiledTestPlan,
        _ddl_sql: &str,
        _db_url: Option<&str>,
        _filter: Option<&str>,
    ) -> Result<TestSummary, String> {
        Ok(TestSummary {
            passed: 1,
            failed: 0,
            outcomes: vec![TestCaseOutcome {
                full_name: self.tag.to_string(),
                error: None,
            }],
        })
    }

    fn explain(&self, _req: ExplainRequest<'_>) -> Result<String, String> {
        Ok(self.tag.to_string())
    }
}

// ---------------------------------------------------------------------------
// Catalog::verify_against & TableSchema helpers
// ---------------------------------------------------------------------------

#[test]
fn catalog_verify_empty_catalogs_and_empty_tables() {
    let empty = Catalog::new();
    assert_eq!(empty.verify_against(&empty), Ok(()));

    let with_empty_table = make_catalog(vec![make_table("empty_t", &[])]);
    assert_eq!(empty.verify_against(&with_empty_table), Ok(()));
    assert_eq!(with_empty_table.verify_against(&with_empty_table), Ok(()));

    let err = with_empty_table.verify_against(&empty).unwrap_err();
    assert_eq!(
        err.mismatches,
        vec![SchemaMismatch::MissingTable {
            table: "empty_t".to_string()
        }]
    );
    assert!(err.to_string().contains("1 mismatch)"));
    assert!(err.to_string().contains("missing table `empty_t`"));
}

#[test]
fn catalog_verify_ignores_extra_tables_and_columns() {
    let expected = make_catalog(vec![make_table("users", &[("id", Type::int())])]);
    let actual = make_catalog(vec![
        make_table(
            "users",
            &[("id", Type::int()), ("extra", Type::scalar("string"))],
        ),
        make_table("audit_log", &[("id", Type::int())]),
    ]);
    assert_eq!(expected.verify_against(&actual), Ok(()));
}

#[test]
fn catalog_verify_nullability_narrowing_allowed_widening_rejected() {
    let expected_nullable = make_catalog(vec![make_table(
        "users",
        &[("bio", Type::maybe(Type::scalar("text")))],
    )]);
    let actual_non_null =
        make_catalog(vec![make_table("users", &[("bio", Type::scalar("text"))])]);

    // Narrowing Maybe<T> -> T is compatible.
    assert_eq!(expected_nullable.verify_against(&actual_non_null), Ok(()));

    // Widening T -> Maybe<T> is incompatible.
    let err = actual_non_null
        .verify_against(&expected_nullable)
        .unwrap_err();
    assert_eq!(
        err.mismatches,
        vec![SchemaMismatch::ColumnTypeMismatch {
            table: "users".to_string(),
            column: "bio".to_string(),
            expected: Type::scalar("text"),
            actual: Type::maybe(Type::scalar("text")),
        }]
    );
}

#[test]
fn catalog_verify_missing_table_skips_its_columns_and_reports_other_mismatches() {
    let expected = make_catalog(vec![
        make_table("gone", &[("a", Type::int()), ("b", Type::bool())]),
        make_table(
            "users",
            &[
                ("id", Type::int()),
                ("missing_col", Type::scalar("text")),
                ("wrong_type", Type::int()),
                ("wrong_maybe", Type::maybe(Type::int())),
            ],
        ),
    ]);
    let actual = make_catalog(vec![make_table(
        "users",
        &[
            ("id", Type::int()),
            ("wrong_type", Type::scalar("text")),
            ("wrong_maybe", Type::scalar("text")),
        ],
    )]);

    let mut err = expected.verify_against(&actual).unwrap_err();
    assert_eq!(err.mismatches.len(), 4);
    assert!(err.mismatches.contains(&SchemaMismatch::MissingTable {
        table: "gone".to_string()
    }));
    assert!(err.mismatches.contains(&SchemaMismatch::MissingColumn {
        table: "users".to_string(),
        column: "missing_col".to_string(),
        expected: Type::scalar("text"),
    }));
    assert!(err
        .mismatches
        .contains(&SchemaMismatch::ColumnTypeMismatch {
            table: "users".to_string(),
            column: "wrong_type".to_string(),
            expected: Type::int(),
            actual: Type::scalar("text"),
        }));
    assert!(err
        .mismatches
        .contains(&SchemaMismatch::ColumnTypeMismatch {
            table: "users".to_string(),
            column: "wrong_maybe".to_string(),
            expected: Type::maybe(Type::int()),
            actual: Type::scalar("text"),
        }));

    err.note = Some("run migrations".to_string());
    let rendered = err.to_string();
    assert!(rendered.contains("4 mismatches)"));
    assert!(rendered.contains("note: run migrations"));
    assert_eq!(SchemaMismatchError { ..err.clone() }, err);
}

#[test]
fn catalog_verify_custom_scalar_types_and_custom_types_metadata() {
    let mut exp_table = make_table(
        "orders",
        &[
            ("status", Type::scalar("text")),
            ("kind", Type::scalar("order_kind")),
        ],
    );
    exp_table
        .custom_types
        .insert("status".to_string(), "order_status".to_string());

    // Live DB introspection omits custom_types metadata; verify_against only compares columns.
    let mut act_table = make_table(
        "orders",
        &[
            ("status", Type::scalar("text")),
            ("kind", Type::scalar("order_kind")),
        ],
    );
    act_table
        .custom_types
        .insert("status".to_string(), "other_enum".to_string());

    assert_eq!(
        make_catalog(vec![exp_table.clone()]).verify_against(&make_catalog(vec![act_table])),
        Ok(())
    );

    // Distinct custom scalar type names in columns are rejected.
    let act_wrong_scalar = make_catalog(vec![make_table(
        "orders",
        &[
            ("status", Type::scalar("text")),
            ("kind", Type::scalar("different_kind")),
        ],
    )]);
    assert!(make_catalog(vec![exp_table])
        .verify_against(&act_wrong_scalar)
        .is_err());
}

#[test]
fn table_schema_insert_requirements_and_serde_skips() {
    let mut t = make_table(
        "items",
        &[
            ("id", Type::int()),
            ("name", Type::scalar("text")),
            ("note", Type::maybe(Type::scalar("text"))),
            ("computed", Type::int()),
        ],
    );
    t.defaults.insert("id".to_string());
    t.generated.insert("computed".to_string());

    assert!(!t.is_required_on_insert("id"));
    assert!(t.is_required_on_insert("name"));
    assert!(!t.is_required_on_insert("note"));
    assert!(!t.is_required_on_insert("computed"));
    assert!(!t.is_required_on_insert("nonexistent"));
    assert!(t.has_default("id"));
    assert!(t.is_generated("computed"));
    assert_eq!(t.record_type().fields, t.columns);

    let minimal = make_table("plain", &[("x", Type::int())]);
    let val = serde_json::to_value(&minimal).unwrap();
    let obj = val.as_object().unwrap();
    assert!(!obj.contains_key("defaults"));
    assert!(!obj.contains_key("generated"));
    assert!(!obj.contains_key("custom_types"));
    assert!(!obj.contains_key("doc"));
    assert_eq!(
        serde_json::from_value::<TableSchema>(val).unwrap(),
        minimal
    );
}

#[test]
fn catalog_loaders_error_paths() {
    assert!(load_catalog_from_json("not json").is_err());

    let missing = std::env::temp_dir().join("rpcql_core_missing_schema_12345.json");
    assert!(load_catalog_from_json_file(&missing).is_err());
    assert!(load_catalog_from_ddl_files(&[PathBuf::from(&missing)], &MockDialect).is_err());

    // Valid DDL file with MockDialect fails in dialect.load_schema_ddl.
    let tmp_ddl = std::env::temp_dir().join(format!(
        "rpcql_core_test_ddl_{}.sql",
        std::process::id()
    ));
    std::fs::write(&tmp_ddl, "CREATE TABLE t (id INT);").unwrap();
    let res = load_catalog_from_ddl_files(&[tmp_ddl.clone()], &MockDialect);
    let _ = std::fs::remove_file(&tmp_ddl);
    assert!(res.unwrap_err().contains("failed to load DDL"));
}

// ---------------------------------------------------------------------------
// expand_record
// ---------------------------------------------------------------------------

#[test]
fn expand_record_lit_row_and_errors() {
    let lit = rec_lit(vec![
        ("b", lit_int(2)),
        ("a", lit_int(1)),
        ("a", lit_int(99)),
    ]);
    let expanded = expand_record(&lit).unwrap();
    let keys: Vec<&String> = expanded.keys().collect();
    assert_eq!(keys, vec!["a", "b"]);
    assert_eq!(expanded["a"], lit_int(99));

    assert!(expand_record(&rec_lit(vec![])).unwrap().is_empty());

    let r_ty = rec_type(&[("id", Type::int()), ("ok", Type::bool())]);
    let from_row = expand_record(&row_expr(3, r_ty)).unwrap();
    assert_eq!(from_row["id"], col(3, "id", Type::int()));
    assert_eq!(from_row["ok"], col(3, "ok", Type::bool()));

    let bad_row = ScalarIr {
        kind: ScalarIrKind::Row(RowId(0)),
        ty: Type::int(),
    };
    assert!(expand_record(&bad_row).is_err());
    assert!(expand_record(&lit_int(5)).is_err());
    assert!(expand_record(&col(0, "id", Type::int())).is_err());
}

#[test]
fn expand_record_update_assign_remove_rename_swap_and_nested() {
    let base_ty = rec_type(&[
        ("a", Type::int()),
        ("b", Type::int()),
        ("c", Type::int()),
        ("d", Type::int()),
    ]);
    // Simultaneous swap a <-> b, remove c, overwrite d, add e, rename nonexistent ignored.
    let updated = ScalarIr {
        kind: ScalarIrKind::RecordUpdate {
            base: Box::new(row_expr(0, base_ty.clone())),
            assigns: vec![("d".to_string(), lit_int(42)), ("e".to_string(), lit_int(7))],
            removes: vec!["c".to_string(), "missing".to_string()],
            renames: vec![
                ("a".to_string(), "b".to_string()),
                ("b".to_string(), "a".to_string()),
                ("nope".to_string(), "ghost".to_string()),
            ],
        },
        ty: base_ty,
    };
    let map = expand_record(&updated).unwrap();
    assert_eq!(map.len(), 4);
    assert_eq!(map["a"], col(0, "b", Type::int()));
    assert_eq!(map["b"], col(0, "a", Type::int()));
    assert!(!map.contains_key("c"));
    assert_eq!(map["d"], lit_int(42));
    assert_eq!(map["e"], lit_int(7));
    assert!(!map.contains_key("ghost"));

    // Assign overrides a rename targeting the same destination name.
    let nested = ScalarIr {
        kind: ScalarIrKind::RecordUpdate {
            base: Box::new(updated),
            assigns: vec![("x".to_string(), lit_int(100))],
            removes: vec![],
            renames: vec![("a".to_string(), "x".to_string())],
        },
        ty: Type::Record(RecordType::empty()),
    };
    let nested_map = expand_record(&nested).unwrap();
    assert!(!nested_map.contains_key("a"));
    assert_eq!(nested_map["x"], lit_int(100));

    // Propagates error from non-record base.
    let bad_nested = ScalarIr {
        kind: ScalarIrKind::RecordUpdate {
            base: Box::new(lit_int(1)),
            assigns: vec![],
            removes: vec![],
            renames: vec![],
        },
        ty: Type::Record(RecordType::empty()),
    };
    assert!(expand_record(&bad_nested).is_err());
}

// ---------------------------------------------------------------------------
// compute_needed_cols
// ---------------------------------------------------------------------------

#[test]
fn prune_scan_filter_map_sort_limit_offset_and_dead_node() {
    let user_ty = rec_type(&[
        ("id", Type::int()),
        ("name", Type::scalar("text")),
        ("age", Type::int()),
        ("unused", Type::scalar("text")),
    ]);
    let proj_ty = rec_type(&[("name", Type::scalar("text"))]);

    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "users".to_string(),
                },
                row_type: user_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred: eq_expr(col(0, "age", Type::int()), lit_int(30)),
                },
                row_type: user_ty.clone(),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Sort {
                    input: RelId(1),
                    keys: vec![SortKeyIr {
                        field: "id".to_string(),
                        dir: SortDir::Desc,
                        unknowns: UnknownsOrder::First,
                    }],
                },
                row_type: user_ty.clone(),
            },
            RelNode {
                id: RelId(3),
                kind: RelNodeKind::Limit {
                    input: RelId(2),
                    count: 10,
                },
                row_type: user_ty.clone(),
            },
            RelNode {
                id: RelId(4),
                kind: RelNodeKind::Offset {
                    input: RelId(3),
                    count: 5,
                },
                row_type: user_ty.clone(),
            },
            RelNode {
                id: RelId(5),
                kind: RelNodeKind::Map {
                    input: RelId(4),
                    row: RowId(1),
                    proj: rec_lit(vec![("name", col(1, "name", Type::scalar("text")))]),
                },
                row_type: proj_ty,
            },
            // Unreachable node after root.
            RelNode {
                id: RelId(6),
                kind: RelNodeKind::Scan {
                    table: "dead".to_string(),
                },
                row_type: user_ty,
            },
        ],
        root: RelId(5),
        row_lock: None,
    };

    let needed = compute_needed_cols(&graph).unwrap();
    assert_eq!(needed[&RelId(5)], cols_set(&["name"]));
    assert_eq!(needed[&RelId(4)], cols_set(&["name"]));
    assert_eq!(needed[&RelId(3)], cols_set(&["name"]));
    assert_eq!(needed[&RelId(2)], cols_set(&["name"]));
    assert_eq!(needed[&RelId(1)], cols_set(&["id", "name"]));
    assert_eq!(needed[&RelId(0)], cols_set(&["age", "id", "name"]));
    assert!(!needed.contains_key(&RelId(6)));
}

#[test]
fn prune_distinct_keeps_all_input_columns() {
    let row_ty = rec_type(&[
        ("a", Type::int()),
        ("b", Type::int()),
        ("c", Type::int()),
    ]);
    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "t".to_string(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Distinct { input: RelId(0) },
                row_type: row_ty,
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(0),
                    proj: rec_lit(vec![("a", col(0, "a", Type::int()))]),
                },
                row_type: rec_type(&[("a", Type::int())]),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };

    let needed = compute_needed_cols(&graph).unwrap();
    assert_eq!(needed[&RelId(1)], cols_set(&["a"]));
    assert_eq!(needed[&RelId(0)], cols_set(&["a", "b", "c"]));
}

#[test]
fn prune_group_by_aggregate_window_and_empty_projection() {
    let row_ty = rec_type(&[
        ("dept", Type::int()),
        ("team", Type::int()),
        ("salary", Type::int()),
        ("bonus", Type::int()),
        ("unused", Type::int()),
    ]);

    // GroupBy keeps grouping keys even if not projected, prunes unrequested aggregate inputs.
    let gb_ty = rec_type(&[("total", Type::int()), ("max_bonus", Type::int())]);
    let gb_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "emp".to_string(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::GroupBy {
                    input: RelId(0),
                    row: RowId(0),
                    keys: vec!["dept".to_string(), "team".to_string()],
                    proj: rec_lit(vec![
                        (
                            "total",
                            ScalarIr {
                                kind: ScalarIrKind::Agg {
                                    kind: AggKind::Sum,
                                    arg: Some(Box::new(col(0, "salary", Type::int()))),
                                },
                                ty: Type::int(),
                            },
                        ),
                        (
                            "max_bonus",
                            ScalarIr {
                                kind: ScalarIrKind::Agg {
                                    kind: AggKind::Max,
                                    arg: Some(Box::new(col(0, "bonus", Type::int()))),
                                },
                                ty: Type::int(),
                            },
                        ),
                    ]),
                },
                row_type: gb_ty,
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(1),
                    proj: rec_lit(vec![("total", col(1, "total", Type::int()))]),
                },
                row_type: rec_type(&[("total", Type::int())]),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    let gb_needed = compute_needed_cols(&gb_graph).unwrap();
    assert_eq!(gb_needed[&RelId(0)], cols_set(&["dept", "salary", "team"]));

    // Aggregate with COUNT(*) yields empty needed column set on input scan.
    let agg_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "emp".to_string(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Aggregate {
                    input: RelId(0),
                    row: RowId(0),
                    proj: rec_lit(vec![(
                        "cnt",
                        ScalarIr {
                            kind: ScalarIrKind::Agg {
                                kind: AggKind::CountAll,
                                arg: None,
                            },
                            ty: Type::int(),
                        },
                    )]),
                },
                row_type: rec_type(&[("cnt", Type::int())]),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let agg_needed = compute_needed_cols(&agg_graph).unwrap();
    assert_eq!(agg_needed.get(&RelId(0)), Some(&BTreeSet::new()));

    // Empty column projection via Map({}).
    let empty_map_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "emp".to_string(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: rec_lit(vec![]),
                },
                row_type: Type::Record(RecordType::empty()),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let empty_needed = compute_needed_cols(&empty_map_graph).unwrap();
    assert_eq!(empty_needed.get(&RelId(0)), Some(&BTreeSet::new()));
    assert_eq!(empty_needed.get(&RelId(1)), Some(&BTreeSet::new()));

    // Window keeps partition_by + order_by + only requested proj fields.
    let win_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "emp".to_string(),
                },
                row_type: row_ty,
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Window {
                    input: RelId(0),
                    row: RowId(0),
                    partition_by: vec!["dept".to_string()],
                    order_by: vec![SortKeyIr {
                        field: "salary".to_string(),
                        dir: SortDir::Desc,
                        unknowns: UnknownsOrder::Last,
                    }],
                    frame: Some(WindowFrame {
                        mode: WindowFrameMode::Rows,
                        start: WindowFrameBound::UnboundedPreceding,
                        end: WindowFrameBound::CurrentRow,
                    }),
                    proj: rec_lit(vec![
                        (
                            "rn",
                            ScalarIr {
                                kind: ScalarIrKind::WindowCall {
                                    kind: WindowFnKind::RowNumber,
                                    args: vec![],
                                },
                                ty: Type::int(),
                            },
                        ),
                        (
                            "prev_bonus",
                            ScalarIr {
                                kind: ScalarIrKind::WindowCall {
                                    kind: WindowFnKind::Lag,
                                    args: vec![col(0, "bonus", Type::int())],
                                },
                                ty: Type::int(),
                            },
                        ),
                    ]),
                },
                row_type: rec_type(&[("rn", Type::int()), ("prev_bonus", Type::int())]),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(1),
                    proj: rec_lit(vec![("rn", col(1, "rn", Type::int()))]),
                },
                row_type: rec_type(&[("rn", Type::int())]),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    let win_needed = compute_needed_cols(&win_graph).unwrap();
    assert_eq!(win_needed[&RelId(0)], cols_set(&["dept", "salary"]));
}

#[test]
fn prune_all_seven_join_kinds_and_merged_keys() {
    let l_ty = rec_type(&[
        ("id", Type::int()),
        ("l_val", Type::int()),
        ("l_unused", Type::int()),
    ]);
    let r_ty = rec_type(&[
        ("id", Type::int()),
        ("r_val", Type::int()),
        ("r_unused", Type::int()),
    ]);
    let pred = Some(eq_expr(
        col(0, "id", Type::int()),
        col(1, "id", Type::int()),
    ));

    // Inner, Left, Right, Outer, Cross with explicit projection.
    for kind in [
        JoinKind::Inner,
        JoinKind::Left,
        JoinKind::Right,
        JoinKind::Outer,
        JoinKind::Cross,
    ] {
        let j_pred = if kind == JoinKind::Cross {
            None
        } else {
            pred.clone()
        };
        let graph = RelGraph {
            nodes: vec![
                RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan {
                        table: "l".to_string(),
                    },
                    row_type: l_ty.clone(),
                },
                RelNode {
                    id: RelId(1),
                    kind: RelNodeKind::Scan {
                        table: "r".to_string(),
                    },
                    row_type: r_ty.clone(),
                },
                RelNode {
                    id: RelId(2),
                    kind: RelNodeKind::Join {
                        kind,
                        left: RelId(0),
                        right: RelId(1),
                        left_row: RowId(0),
                        right_row: RowId(1),
                        pred: j_pred,
                        proj: Some(rec_lit(vec![
                            ("lv", col(0, "l_val", Type::int())),
                            ("rv", col(1, "r_val", Type::int())),
                        ])),
                        merged_keys: vec![],
                    },
                    row_type: rec_type(&[("lv", Type::int()), ("rv", Type::int())]),
                },
                RelNode {
                    id: RelId(3),
                    kind: RelNodeKind::Map {
                        input: RelId(2),
                        row: RowId(2),
                        proj: rec_lit(vec![("lv", col(2, "lv", Type::int()))]),
                    },
                    row_type: rec_type(&[("lv", Type::int())]),
                },
            ],
            root: RelId(3),
            row_lock: None,
        };
        let needed = compute_needed_cols(&graph).unwrap();
        if kind == JoinKind::Cross {
            assert_eq!(needed[&RelId(0)], cols_set(&["l_val"]), "{kind:?}");
            assert_eq!(needed[&RelId(1)], BTreeSet::new(), "{kind:?}");
        } else {
            assert_eq!(needed[&RelId(0)], cols_set(&["id", "l_val"]), "{kind:?}");
            assert_eq!(needed[&RelId(1)], cols_set(&["id"]), "{kind:?}");
        }
    }

    // Filter (semi) and Exclude (anti): right side only needs predicate columns, never output cols.
    let shared_name_r_ty = rec_type(&[
        ("r_key", Type::int()),
        ("l_val", Type::int()),
        ("r_unused", Type::int()),
    ]);
    for kind in [JoinKind::Filter, JoinKind::Exclude] {
        let graph = RelGraph {
            nodes: vec![
                RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan {
                        table: "l".to_string(),
                    },
                    row_type: l_ty.clone(),
                },
                RelNode {
                    id: RelId(1),
                    kind: RelNodeKind::Scan {
                        table: "r".to_string(),
                    },
                    row_type: shared_name_r_ty.clone(),
                },
                RelNode {
                    id: RelId(2),
                    kind: RelNodeKind::Join {
                        kind,
                        left: RelId(0),
                        right: RelId(1),
                        left_row: RowId(0),
                        right_row: RowId(1),
                        pred: Some(eq_expr(
                            col(0, "id", Type::int()),
                            col(1, "r_key", Type::int()),
                        )),
                        proj: None,
                        merged_keys: vec![],
                    },
                    row_type: l_ty.clone(),
                },
                RelNode {
                    id: RelId(3),
                    kind: RelNodeKind::Map {
                        input: RelId(2),
                        row: RowId(2),
                        proj: rec_lit(vec![("l_val", col(2, "l_val", Type::int()))]),
                    },
                    row_type: rec_type(&[("l_val", Type::int())]),
                },
            ],
            root: RelId(3),
            row_lock: None,
        };
        let needed = compute_needed_cols(&graph).unwrap();
        assert_eq!(needed[&RelId(0)], cols_set(&["id", "l_val"]), "{kind:?}");
        assert_eq!(needed[&RelId(1)], cols_set(&["r_key"]), "{kind:?}");
    }

    // Filter join with pred: None leaves right scan empty.
    let no_pred_semi = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "l".to_string(),
                },
                row_type: rec_type(&[("id", Type::int())]),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Scan {
                    table: "r".to_string(),
                },
                row_type: rec_type(&[("x", Type::int())]),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Filter,
                    left: RelId(0),
                    right: RelId(1),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: None,
                    proj: None,
                    merged_keys: vec![],
                },
                row_type: rec_type(&[("id", Type::int())]),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    let np_needed = compute_needed_cols(&no_pred_semi).unwrap();
    assert_eq!(np_needed[&RelId(1)], BTreeSet::new());

    // Flat join (proj: None) with merged_keys adds merged key to both sides, non-merged to owner.
    let flat_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "l".to_string(),
                },
                row_type: l_ty,
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Scan {
                    table: "r".to_string(),
                },
                row_type: r_ty,
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Outer,
                    left: RelId(0),
                    right: RelId(1),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: None,
                    proj: None,
                    merged_keys: vec![("id".to_string(), Type::int())],
                },
                row_type: rec_type(&[
                    ("id", Type::int()),
                    ("l_val", Type::int()),
                    ("r_val", Type::int()),
                ]),
            },
            RelNode {
                id: RelId(3),
                kind: RelNodeKind::Map {
                    input: RelId(2),
                    row: RowId(2),
                    proj: rec_lit(vec![
                        ("id", col(2, "id", Type::int())),
                        ("r_val", col(2, "r_val", Type::int())),
                    ]),
                },
                row_type: rec_type(&[("id", Type::int()), ("r_val", Type::int())]),
            },
        ],
        root: RelId(3),
        row_lock: None,
    };
    let flat_needed = compute_needed_cols(&flat_graph).unwrap();
    assert_eq!(flat_needed[&RelId(0)], cols_set(&["id"]));
    assert_eq!(flat_needed[&RelId(1)], cols_set(&["id", "r_val"]));
}

#[test]
fn prune_set_ops_and_shared_dag_nodes() {
    let row_ty = rec_type(&[
        ("a", Type::int()),
        ("b", Type::int()),
        ("c", Type::int()),
    ]);

    for kind in [
        SetOpKind::UnionAll,
        SetOpKind::Union,
        SetOpKind::Intersect,
        SetOpKind::Except,
    ] {
        let graph = RelGraph {
            nodes: vec![
                RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan {
                        table: "t1".to_string(),
                    },
                    row_type: row_ty.clone(),
                },
                RelNode {
                    id: RelId(1),
                    kind: RelNodeKind::Scan {
                        table: "t2".to_string(),
                    },
                    row_type: row_ty.clone(),
                },
                RelNode {
                    id: RelId(2),
                    kind: RelNodeKind::SetOp {
                        kind,
                        left: RelId(0),
                        right: RelId(1),
                    },
                    row_type: row_ty.clone(),
                },
                RelNode {
                    id: RelId(3),
                    kind: RelNodeKind::Map {
                        input: RelId(2),
                        row: RowId(0),
                        proj: rec_lit(vec![("a", col(0, "a", Type::int()))]),
                    },
                    row_type: rec_type(&[("a", Type::int())]),
                },
            ],
            root: RelId(3),
            row_lock: None,
        };
        let needed = compute_needed_cols(&graph).unwrap();
        let expected = if kind == SetOpKind::UnionAll {
            cols_set(&["a"])
        } else {
            cols_set(&["a", "b", "c"])
        };
        assert_eq!(needed[&RelId(0)], expected, "{kind:?}");
        assert_eq!(needed[&RelId(1)], expected, "{kind:?}");
    }

    // Shared DAG node (self-join diamond): columns from both branches are unioned.
    let emp_ty = rec_type(&[
        ("id", Type::int()),
        ("mgr_id", Type::int()),
        ("name", Type::scalar("text")),
        ("secret", Type::scalar("text")),
    ]);
    let shared_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "emp".to_string(),
                },
                row_type: emp_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred: lit_bool(true),
                },
                row_type: emp_ty.clone(),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Left,
                    left: RelId(1),
                    right: RelId(0),
                    left_row: RowId(1),
                    right_row: RowId(2),
                    pred: Some(eq_expr(
                        col(1, "mgr_id", Type::int()),
                        col(2, "id", Type::int()),
                    )),
                    proj: Some(rec_lit(vec![(
                        "mgr_name",
                        col(2, "name", Type::scalar("text")),
                    )])),
                    merged_keys: vec![],
                },
                row_type: rec_type(&[("mgr_name", Type::scalar("text"))]),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    let shared_needed = compute_needed_cols(&shared_graph).unwrap();
    assert_eq!(shared_needed[&RelId(1)], cols_set(&["mgr_id"]));
    assert_eq!(shared_needed[&RelId(0)], cols_set(&["id", "mgr_id", "name"]));
}

#[test]
fn prune_collects_cols_across_nested_scalar_variants_and_propagates_bad_proj() {
    let row_ty = rec_type(&[
        ("c1", Type::int()),
        ("c2", Type::int()),
        ("c3", Type::int()),
        ("c4", Type::int()),
        ("c5", Type::int()),
        ("c6", Type::int()),
        ("c7", Type::int()),
        ("c8", Type::int()),
    ]);
    let complex_pred = ScalarIr {
        kind: ScalarIrKind::If {
            cond: Box::new(ScalarIr {
                kind: ScalarIrKind::IsUnknown(Box::new(col(0, "c1", Type::int()))),
                ty: Type::bool(),
            }),
            then_expr: Box::new(ScalarIr {
                kind: ScalarIrKind::InList {
                    expr: Box::new(ScalarIr {
                        kind: ScalarIrKind::Unary {
                            op: UnOp::Neg,
                            expr: Box::new(col(0, "c2", Type::int())),
                        },
                        ty: Type::int(),
                    }),
                    items: vec![
                        col(0, "c3", Type::int()),
                        // Different RowId must be ignored.
                        col(99, "c8", Type::int()),
                    ],
                },
                ty: Type::bool(),
            }),
            else_expr: Box::new(ScalarIr {
                kind: ScalarIrKind::InParam {
                    expr: Box::new(ScalarIr {
                        kind: ScalarIrKind::Cast {
                            expr: Box::new(ScalarIr {
                                kind: ScalarIrKind::HostCall {
                                    name: "f".to_string(),
                                    args: vec![
                                        col(0, "c4", Type::int()),
                                        ScalarIr {
                                            kind: ScalarIrKind::InCapture {
                                                expr: Box::new(col(0, "c5", Type::int())),
                                                capture: 0,
                                            },
                                            ty: Type::bool(),
                                        },
                                        ScalarIr {
                                            kind: ScalarIrKind::CallbackCall {
                                                capture: 1,
                                                args: vec![col(0, "c6", Type::int())],
                                            },
                                            ty: Type::int(),
                                        },
                                    ],
                                },
                                ty: Type::int(),
                            }),
                            target: ScalarType::int(),
                        },
                        ty: Type::int(),
                    }),
                    param: 0,
                },
                ty: Type::bool(),
            }),
        },
        ty: Type::bool(),
    };
    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "t".to_string(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred: complex_pred,
                },
                row_type: row_ty,
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(0),
                    proj: rec_lit(vec![]),
                },
                row_type: Type::Record(RecordType::empty()),
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    let needed = compute_needed_cols(&graph).unwrap();
    assert_eq!(
        needed[&RelId(0)],
        cols_set(&["c1", "c2", "c3", "c4", "c5", "c6"])
    );

    // Non-record projection in Map returns DialectError.
    let bad = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "t".to_string(),
                },
                row_type: rec_type(&[("a", Type::int())]),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: lit_int(1),
                },
                row_type: rec_type(&[("a", Type::int())]),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    assert!(compute_needed_cols(&bad).is_err());
}

// ---------------------------------------------------------------------------
// LineIndex & Span / Spanned
// ---------------------------------------------------------------------------

#[test]
fn line_index_empty_and_trailing_newlines() {
    let empty = "";
    let idx = LineIndex::new(empty);
    assert_eq!(idx.line_count(), 1);
    assert_eq!(idx.line_col_utf8(empty, 0), (0, 0));
    assert_eq!(idx.line_col_utf16(empty, 0), (0, 0));
    assert_eq!(idx.line_col_utf8(empty, 10), (0, 0));
    assert_eq!(idx.offset_from_utf16(empty, 0, 0), 0);
    assert_eq!(idx.offset_from_utf16(empty, 0, 10), 0);
    assert_eq!(idx.offset_from_utf16(empty, 3, 0), 0);

    let trailing = "ab\n";
    let t_idx = LineIndex::new(trailing);
    assert_eq!(t_idx.line_count(), 2);
    assert_eq!(t_idx.line_col_utf8(trailing, 2), (0, 2));
    assert_eq!(t_idx.line_col_utf8(trailing, 3), (1, 0));
    assert_eq!(t_idx.line_col_utf16(trailing, 99), (1, 0));
    assert_eq!(t_idx.offset_from_utf16(trailing, 0, 2), 2);
    assert_eq!(t_idx.offset_from_utf16(trailing, 0, 99), 2);
    assert_eq!(t_idx.offset_from_utf16(trailing, 1, 0), 3);
    assert_eq!(t_idx.offset_from_utf16(trailing, 1, 99), 3);
    assert_eq!(t_idx.offset_from_utf16(trailing, 2, 0), 3);

    let only_nl = "\n\n";
    assert_eq!(LineIndex::new(only_nl).line_count(), 3);
}

#[test]
fn line_index_crlf_basic_positions() {
    let src = "ab\r\ncd\r\n";
    let idx = LineIndex::new(src);
    assert_eq!(idx.line_count(), 3);
    assert_eq!(idx.line_col_utf8(src, 0), (0, 0));
    assert_eq!(idx.line_col_utf8(src, 2), (0, 2));
    assert_eq!(idx.line_col_utf8(src, 4), (1, 0));
    assert_eq!(idx.line_col_utf8(src, 8), (2, 0));
    assert_eq!(idx.offset_from_utf16(src, 0, 2), 2);
    assert_eq!(idx.offset_from_utf16(src, 1, 0), 4);
    assert_eq!(idx.offset_from_utf16(src, 1, 2), 6);
    assert_eq!(idx.offset_from_utf16(src, 2, 0), 8);
}

#[test]
fn line_index_crlf_clamps_past_eol_before_cr() {
    let src = "ab\r\ncd";
    let idx = LineIndex::new(src);
    assert_eq!(idx.offset_from_utf16(src, 0, 99), 2);
    assert_eq!(idx.offset_from_utf16(src, 0, 3), 2);
}

#[test]
fn line_index_multibyte_clamping_and_mid_surrogate_utf16() {
    // 'é' (2 UTF-8, 1 UTF-16), '中' (3 UTF-8, 1 UTF-16), '🦀' (4 UTF-8, 2 UTF-16), 'x' (1 UTF-8, 1 UTF-16)
    let src = "é中🦀x";
    let idx = LineIndex::new(src);

    // Mid-codepoint byte offsets floor down to character start.
    assert_eq!(idx.line_col_utf8(src, 1), (0, 0));
    assert_eq!(idx.line_col_utf16(src, 1), (0, 0));
    assert_eq!(idx.line_col_utf8(src, 3), (0, 1));
    assert_eq!(idx.line_col_utf8(src, 4), (0, 1));
    assert_eq!(idx.line_col_utf8(src, 6), (0, 2));
    assert_eq!(idx.line_col_utf16(src, 8), (0, 2));

    // Exact boundary at 'x' (byte 9 = 2+3+4, utf8 col 3, utf16 col 4 = 1+1+2).
    assert_eq!(idx.line_col_utf8(src, 9), (0, 3));
    assert_eq!(idx.line_col_utf16(src, 9), (0, 4));
    assert_eq!(idx.offset_from_utf16(src, 0, 4), 9);

    // UTF-16 col 3 lands in the middle of '🦀'; offset_from_utf16 snaps to a valid UTF-8 boundary (after '🦀').
    let mid = idx.offset_from_utf16(src, 0, 3);
    assert!(src.is_char_boundary(mid));
    assert_eq!(mid, 9);
}

#[test]
fn span_merge_and_spanned_map() {
    let a = Span::new(10, 20);
    let b = Span::new(5, 15);
    assert_eq!(a.merge(b), Span::new(5, 20));
    assert_eq!(b.merge(a), Span::new(5, 20));
    assert_eq!(a.merge(a), a);

    let s = Spanned::new(21, a).map(|n| n * 2);
    assert_eq!(s.node, 42);
    assert_eq!(s.span, a);
}

// ---------------------------------------------------------------------------
// find_ddl_symbol_span
// ---------------------------------------------------------------------------

#[test]
fn find_ddl_symbol_span_edge_cases() {
    let ddl = "\
# MySQL hash comment: CREATE TABLE ignored (id INT);
CREATE VIEW v AS SELECT 1;
CREATE INDEX idx_u ON users (id);
CREATE TABLE temp_as AS SELECT 1 AS id;
CREATE TEMP TABLE t1 (id INT);
CREATE TEMPORARY TABLE t2 (
    price DECIMAL(10, 2),
    CHECK (price > 0 AND (price < 1000)),
    primary_id INT,
    \"primary\" INT,
    label TEXT DEFAULT 'it''s, a (test)',
    PRIMARY KEY (primary_id),
    CONSTRAINT fk_x FOREIGN KEY (primary_id) REFERENCES t1(id),
    INDEX idx_p (price),
    KEY k_p (price),
    FULLTEXT (label),
    SPATIAL (label),
    `quoted_key` INT,
);
CREATE TABLE t3 (id INT, \"café\" TEXT);
";
    assert!(find_ddl_symbol_span(ddl, "ignored", None).is_none());
    assert!(find_ddl_symbol_span(ddl, "v", None).is_none());
    assert!(find_ddl_symbol_span(ddl, "idx_u", None).is_none());
    assert!(find_ddl_symbol_span(ddl, "temp_as", Some("id")).is_none());
    assert!(find_ddl_symbol_span(ddl, "temp_as", None).is_some());

    let t1 = find_ddl_symbol_span(ddl, "T1", None).unwrap();
    assert_eq!(&ddl[t1.start..t1.end], "t1");

    let p = find_ddl_symbol_span(ddl, "t2", Some("PRICE")).unwrap();
    assert_eq!(&ddl[p.start..p.end], "price");

    // Prefix of constraint keyword is still matched as a column.
    let pid = find_ddl_symbol_span(ddl, "t2", Some("primary_id")).unwrap();
    assert_eq!(&ddl[pid.start..pid.end], "primary_id");

    // Quoted constraint keyword is matched as a column, unquoted constraint keyword is not.
    let q_prim = find_ddl_symbol_span(ddl, "t2", Some("primary")).unwrap();
    assert_eq!(&ddl[q_prim.start..q_prim.end], "\"primary\"");
    for kw in [
        "check",
        "constraint",
        "foreign",
        "index",
        "key",
        "fulltext",
        "spatial",
    ] {
        assert!(find_ddl_symbol_span(ddl, "t2", Some(kw)).is_none(), "{kw}");
    }

    let lbl = find_ddl_symbol_span(ddl, "t2", Some("label")).unwrap();
    assert_eq!(&ddl[lbl.start..lbl.end], "label");

    let qk = find_ddl_symbol_span(ddl, "t2", Some("quoted_key")).unwrap();
    assert_eq!(&ddl[qk.start..qk.end], "`quoted_key`");

    // Multi-byte UTF-8 inside quoted identifier.
    let cafe = find_ddl_symbol_span(ddl, "t3", Some("café")).unwrap();
    assert_eq!(&ddl[cafe.start..cafe.end], "\"café\"");

    // Second table's `id` does not match first table's `id`.
    let t1_id = find_ddl_symbol_span(ddl, "t1", Some("id")).unwrap();
    let t3_id = find_ddl_symbol_span(ddl, "t3", Some("id")).unwrap();
    assert!(t3_id.start > t1_id.start);

    // Unterminated block comment does not panic and hides subsequent DDL.
    assert!(find_ddl_symbol_span("/* CREATE TABLE hidden (id INT);", "hidden", None).is_none());
}

#[test]
fn find_ddl_symbol_span_unescapes_doubled_quotes() {
    let ddl = r#"CREATE TABLE "a""b" ("c""d" INT);"#;
    let t = find_ddl_symbol_span(ddl, "a\"b", None).expect("expected escaped table span");
    assert_eq!(&ddl[t.start..t.end], r#""a""b""#);

    let c = find_ddl_symbol_span(ddl, "a\"b", Some("c\"d")).expect("expected escaped col span");
    assert_eq!(&ddl[c.start..c.end], r#""c""d""#);
}

#[test]
fn find_ddl_symbol_span_unterminated_quoted_ident_does_not_truncate() {
    assert_eq!(find_ddl_symbol_span("CREATE TABLE \"users", "user", None), None);
}

// ---------------------------------------------------------------------------
// CompiledModule::content_hash
// ---------------------------------------------------------------------------

#[test]
fn compiled_module_content_hash_determinism_and_sensitivity() {
    let base = empty_module();
    let h1 = base.content_hash().unwrap();
    let h2 = base.content_hash().unwrap();
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 64);
    assert!(h1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    assert_eq!(h1, sha256_hex(&serde_json::to_vec(&base).unwrap()));

    let mut m_ver = base.clone();
    m_ver.format_version = 1;
    assert_ne!(m_ver.content_hash().unwrap(), h1);

    let mut m_dialect = base.clone();
    m_dialect.dialect = "postgres".to_string();
    assert_ne!(m_dialect.content_hash().unwrap(), h1);

    let mut m_schema = base.clone();
    m_schema
        .schema
        .add_table(make_table("users", &[("id", Type::int())]));
    assert_ne!(m_schema.content_hash().unwrap(), h1);

    let mut m_ref = base.clone();
    m_ref
        .referenced_schema
        .add_table(make_table("users", &[("id", Type::int())]));
    assert_ne!(m_ref.content_hash().unwrap(), h1);

    let mut m_struct = base.clone();
    m_struct.structs.push(StructDef {
        id: StructId(0),
        module: vec![],
        name: "S".to_string(),
        type_params: vec![],
        fields: vec![],
        doc: None,
    });
    assert_ne!(m_struct.content_hash().unwrap(), h1);

    let mut m_enum = base.clone();
    m_enum.enums.push(EnumDef {
        id: EnumId(0),
        module: vec![],
        name: "E".to_string(),
        type_params: vec![],
        variants: vec![],
        doc: None,
    });
    assert_ne!(m_enum.content_hash().unwrap(), h1);

    let mut m_fn = base.clone();
    m_fn.functions.push(ScriptFn {
        id: FnId(0),
        module: vec![],
        name: "f".to_string(),
        doc: None,
        type_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::Unit,
        body: dummy_block(Type::Unit),
        locals: vec![],
    });
    assert_ne!(m_fn.content_hash().unwrap(), h1);

    let mut m_q = base.clone();
    m_q.queries.push(sample_query(0, "q1"));
    let h_q = m_q.content_hash().unwrap();
    assert_ne!(h_q, h1);

    let mut m_q_lock = m_q.clone();
    m_q_lock.queries[0].uses_row_locking = true;
    assert_ne!(m_q_lock.content_hash().unwrap(), h_q);

    let mut m_mod = base.clone();
    m_mod.modifications.push(ScriptMod {
        id: ModId(0),
        module: vec![],
        name: "m1".to_string(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::mod_ty(Type::int()),
        body: dummy_block(Type::mod_ty(Type::int())),
        locals: vec![],
    });
    assert_ne!(m_mod.content_hash().unwrap(), h1);

    // Vec order affects hash; BTreeMap insertion order does not.
    let mut order_ab = base.clone();
    order_ab.queries = vec![sample_query(0, "a"), sample_query(1, "b")];
    let mut order_ba = base.clone();
    order_ba.queries = vec![sample_query(1, "b"), sample_query(0, "a")];
    assert_ne!(
        order_ab.content_hash().unwrap(),
        order_ba.content_hash().unwrap()
    );

    let mut map_ab = base.clone();
    let mut cols1 = BTreeMap::new();
    cols1.insert("a".to_string(), Type::int());
    cols1.insert("b".to_string(), Type::bool());
    map_ab.schema.add_table(TableSchema::new("t", cols1));

    let mut map_ba = base;
    let mut cols2 = BTreeMap::new();
    cols2.insert("b".to_string(), Type::bool());
    cols2.insert("a".to_string(), Type::int());
    map_ba.schema.add_table(TableSchema::new("t", cols2));
    assert_eq!(
        map_ab.content_hash().unwrap(),
        map_ba.content_hash().unwrap()
    );
}

// ---------------------------------------------------------------------------
// Capabilities & DialectInfo serde defaults
// ---------------------------------------------------------------------------

#[test]
fn capabilities_serde_defaults_and_partial_overrides() {
    let default_caps = Capabilities::default();
    assert!(default_caps.returning);
    assert!(default_caps.full_outer_join);
    assert!(default_caps.targeted_on_conflict);
    assert!(default_caps.framed_ranking_windows);
    assert!(default_caps.row_locking);
    assert!(default_caps.row_lock_share_modifiers);
    assert!(default_caps.row_lock_outer_join);

    let from_empty: Capabilities = serde_json::from_str("{}").unwrap();
    assert_eq!(from_empty, default_caps);

    let partial: Capabilities = serde_json::from_value(json!({
        "returning": false,
        "row_lock_share_modifiers": false,
        "unknown_future_flag": false
    }))
    .unwrap();
    assert!(!partial.returning);
    assert!(partial.full_outer_join);
    assert!(partial.targeted_on_conflict);
    assert!(partial.framed_ranking_windows);
    assert!(partial.row_locking);
    assert!(!partial.row_lock_share_modifiers);
    assert!(partial.row_lock_outer_join);

    let roundtrip: Capabilities =
        serde_json::from_str(&serde_json::to_string(&partial).unwrap()).unwrap();
    assert_eq!(roundtrip, partial);
}

#[test]
fn dialect_info_serde_defaults() {
    let info: DialectInfo = serde_json::from_value(json!({
        "protocol_version": BACKEND_PROTOCOL_VERSION,
        "name": "custom"
    }))
    .unwrap();
    assert_eq!(info.protocol_version, BACKEND_PROTOCOL_VERSION);
    assert_eq!(info.name, "custom");
    assert!(info.scalar_types.is_empty());
    assert_eq!(info.int_literal_type, "int");
    assert_eq!(info.float_literal_type, "float64");
    assert_eq!(info.string_literal_type, "text");
    assert!(info.avg_return_types.is_empty());
    assert!(info.scalar_fns.is_empty());
    assert!(info.agg_fns.is_empty());
    assert_eq!(info.capabilities, Capabilities::default());

    let scalar: ScalarTypeInfo = serde_json::from_value(json!({"name": "blob"})).unwrap();
    assert!(!scalar.numeric && !scalar.orderable && !scalar.equatable);

    let named = NamedFnSig {
        name: "f".to_string(),
        sig: FnSig {
            params: vec![Type::int()],
            ret: Type::bool(),
        },
    };
    assert_eq!(
        serde_json::from_str::<NamedFnSig>(&serde_json::to_string(&named).unwrap()).unwrap(),
        named
    );
}

// ---------------------------------------------------------------------------
// Type::maybe flattening & Type helpers
// ---------------------------------------------------------------------------

#[test]
fn type_maybe_flattening_and_helpers() {
    let once = Type::maybe(Type::int());
    let twice = Type::maybe(once.clone());
    let thrice = Type::maybe(twice.clone());
    assert_eq!(once, Type::Maybe(Box::new(Type::int())));
    assert_eq!(twice, once);
    assert_eq!(thrice, once);
    assert!(once.is_maybe());
    assert!(!Type::int().is_maybe());
    assert_eq!(once.unwrap_maybe(), &Type::int());
    assert_eq!(Type::int().unwrap_maybe(), &Type::int());

    // Does not flatten through List.
    let nested_list = Type::maybe(Type::list(Type::maybe(Type::int())));
    assert_eq!(
        nested_list,
        Type::Maybe(Box::new(Type::List(Box::new(Type::Maybe(Box::new(
            Type::int()
        ))))))
    );

    // substitute flattens Maybe<T> when T = Maybe<int>.
    let tp0 = Type::TypeParam {
        index: 0,
        name: "T".to_string(),
    };
    let tp5 = Type::TypeParam {
        index: 5,
        name: "U".to_string(),
    };
    assert!(tp0.has_type_params());
    assert!(!Type::int().has_type_params());
    assert_eq!(
        Type::maybe(tp0.clone()).substitute(&[Type::maybe(Type::int())]),
        Type::maybe(Type::int())
    );
    assert_eq!(tp5.substitute(&[Type::int()]), tp5);

    // RecordType::nullable wraps non-maybe fields and does not double-wrap Maybe fields.
    let mut fields = BTreeMap::new();
    fields.insert("a".to_string(), Type::int());
    fields.insert("b".to_string(), Type::maybe(Type::bool()));
    let nullable = RecordType::new(fields).nullable();
    assert_eq!(nullable.fields["a"], Type::maybe(Type::int()));
    assert_eq!(nullable.fields["b"], Type::maybe(Type::bool()));

    assert!(Type::bool().is_bool3());
    assert!(Type::maybe(Type::bool()).is_bool3());
    assert!(!Type::int().is_bool3());
    assert!(Type::int().is_column_type());
    assert!(Type::maybe(Type::int()).is_column_type());
    assert!(!Type::list(Type::int()).is_column_type());

    // Display formatting for single-element tuple and compound types.
    assert_eq!(Type::Unit.to_string(), "()");
    assert_eq!(Type::Tuple(vec![Type::int()]).to_string(), "(int,)");
    assert_eq!(
        Type::Tuple(vec![Type::int(), Type::bool()]).to_string(),
        "(int, bool)"
    );
    assert_eq!(
        Type::first(Type::Record(RecordType::empty())).to_string(),
        "First<{}>"
    );
    assert_eq!(
        Type::one(Type::Record(RecordType::empty())).to_string(),
        "One<{}>"
    );
    assert_eq!(Type::Ptr(Box::new(Type::int())).to_string(), "*int");
}

// ---------------------------------------------------------------------------
// BackendRegistry lookup & duplicates
// ---------------------------------------------------------------------------

#[test]
fn backend_registry_lookup_sorting_duplicates_and_explicit_bin() {
    let mut reg = BackendRegistry::new();
    assert!(reg.names().is_empty());
    let err = reg.resolve("sqlite", None).err().unwrap();
    assert!(err.contains("unknown dialect `sqlite`"));

    let b_z = StubBackend::new("zeta", "z1");
    let b_a = StubBackend::new("alpha", "a1");
    reg.register(b_z);
    reg.register(b_a);
    assert_eq!(reg.names(), vec!["alpha", "zeta"]);

    let module = empty_module();
    let args = json!([]);
    let resolved = reg.resolve("alpha", None).unwrap();
    assert_eq!(resolved.name(), "alpha");
    assert_eq!(resolved.emit_artifacts("m", &module, &json!({})).unwrap(), vec![]);
    assert_eq!(
        resolved
            .explain(ExplainRequest {
                module: &module,
                entry: "q",
                args: &args,
                sql_only: true,
                db_url: None,
                ddl_sql: None,
            })
            .unwrap(),
        "a1"
    );

    // Case-sensitive lookup.
    let err = reg.resolve("Alpha", None).err().unwrap();
    assert!(err.contains("alpha, zeta"));

    // Duplicate registration replaces previous backend without duplicating names.
    reg.register(StubBackend::new("alpha", "a2"));
    assert_eq!(reg.names(), vec!["alpha", "zeta"]);
    let replaced = reg.resolve("alpha", None).unwrap();
    assert_eq!(
        replaced
            .explain(ExplainRequest {
                module: &module,
                entry: "q",
                args: &args,
                sql_only: true,
                db_url: None,
                ddl_sql: None,
            })
            .unwrap(),
        "a2"
    );

    // Explicit binary takes precedence over registered builtin and fails if missing.
    let missing_bin = std::env::temp_dir().join("rpcql_nonexistent_backend_98765");
    let bin_err = reg.resolve("alpha", Some(&missing_bin)).err().unwrap();
    assert!(bin_err.contains("failed to spawn"));

    // Executable that immediately exits reports unexpected stdout close.
    let true_bin = Path::new("/bin/true");
    if true_bin.exists() {
        let eof_err = reg.resolve("alpha", Some(true_bin)).err().unwrap();
        assert!(eof_err.contains("closed stdout unexpectedly"));
    }
}

// ---------------------------------------------------------------------------
// InterfaceSchema, RelGraph, ModPlan, CompiledTestPlan serde round-trips
// ---------------------------------------------------------------------------

#[test]
fn interface_schema_serde_round_trip_and_helpers() {
    assert_eq!(qualify_name(&[], "foo", "::"), "foo");
    assert_eq!(
        qualify_name(&["a".to_string(), "b".to_string()], "foo", "::"),
        "a::b::foo"
    );
    assert_eq!(
        qualify_name(&["a".to_string(), "b".to_string()], "foo", "__"),
        "a__b__foo"
    );

    let mut row_map = BTreeMap::new();
    row_map.insert(
        "id".to_string(),
        InterfaceType::Scalar {
            name: "int".to_string(),
        },
    );

    let schema = InterfaceSchema {
        format_version: FORMAT_VERSION,
        dialect: "postgres".to_string(),
        content_hash: "0".repeat(64),
        structs: vec![InterfaceStruct {
            module: vec!["auth".to_string()],
            name: "Page".to_string(),
            type_params: vec!["T".to_string()],
            doc: Some("Paginated response".to_string()),
            fields: vec![
                InterfaceField {
                    name: "items".to_string(),
                    ty: InterfaceType::List {
                        inner: Box::new(InterfaceType::TypeParam {
                            name: "T".to_string(),
                        }),
                    },
                    doc: None,
                },
                InterfaceField {
                    name: "next".to_string(),
                    ty: InterfaceType::Maybe {
                        inner: Box::new(InterfaceType::Scalar {
                            name: "text".to_string(),
                        }),
                    },
                    doc: Some("cursor".to_string()),
                },
                InterfaceField {
                    name: "unit".to_string(),
                    ty: InterfaceType::Unit,
                    doc: None,
                },
                InterfaceField {
                    name: "pair".to_string(),
                    ty: InterfaceType::Tuple {
                        items: vec![
                            InterfaceType::Record {
                                fields: row_map.clone(),
                            },
                            InterfaceType::Struct {
                                module: vec![],
                                name: "Other".to_string(),
                                args: vec![],
                            },
                        ],
                    },
                    doc: None,
                },
                InterfaceField {
                    name: "status".to_string(),
                    ty: InterfaceType::Enum {
                        module: vec!["auth".to_string()],
                        name: "Status".to_string(),
                        args: vec![],
                    },
                    doc: None,
                },
                InterfaceField {
                    name: "many".to_string(),
                    ty: InterfaceType::Rel {
                        row: row_map.clone(),
                        cardinality: RowCardinality::Many,
                    },
                    doc: None,
                },
                InterfaceField {
                    name: "opt".to_string(),
                    ty: InterfaceType::Rel {
                        row: row_map.clone(),
                        cardinality: RowCardinality::Optional,
                    },
                    doc: None,
                },
                InterfaceField {
                    name: "one".to_string(),
                    ty: InterfaceType::Rel {
                        row: row_map.clone(),
                        cardinality: RowCardinality::One,
                    },
                    doc: None,
                },
            ],
        }],
        enums: vec![InterfaceEnum {
            module: vec!["auth".to_string()],
            name: "Status".to_string(),
            type_params: vec![],
            doc: None,
            variants: vec![
                InterfaceVariant {
                    name: "Active".to_string(),
                    doc: None,
                    kind: InterfaceVariantKind::Unit,
                },
                InterfaceVariant {
                    name: "Suspended".to_string(),
                    doc: Some("reason".to_string()),
                    kind: InterfaceVariantKind::Tuple {
                        fields: vec![InterfaceType::Scalar {
                            name: "text".to_string(),
                        }],
                    },
                },
                InterfaceVariant {
                    name: "Deleted".to_string(),
                    doc: None,
                    kind: InterfaceVariantKind::Struct {
                        fields: vec![InterfaceField {
                            name: "at".to_string(),
                            ty: InterfaceType::Scalar {
                                name: "int".to_string(),
                            },
                            doc: None,
                        }],
                    },
                },
            ],
        }],
        queries: vec![InterfaceQuery {
            module: vec!["auth".to_string()],
            name: "get_user".to_string(),
            doc: None,
            params: vec![],
            returns: InterfaceRecordType {
                fields: row_map.clone(),
            },
            return_type: Some(InterfaceType::Rel {
                row: row_map.clone(),
                cardinality: RowCardinality::Optional,
            }),
        }],
        modifications: vec![
            InterfaceMod {
                module: vec!["auth".to_string()],
                name: "delete_user".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Count,
            },
            InterfaceMod {
                module: vec![],
                name: "create_user".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Rows {
                    fields: row_map,
                    cardinality: RowCardinality::Many,
                },
            },
        ],
    };

    assert_eq!(schema.queries[0].runtime_name(), "auth::get_user");
    assert_eq!(schema.queries[0].pg_fn_name(), "auth__get_user");
    assert_eq!(schema.modifications[0].runtime_name(), "auth::delete_user");
    assert_eq!(schema.modifications[0].pg_fn_name(), "auth__delete_user");
    assert_eq!(schema.modifications[1].runtime_name(), "create_user");

    let val = serde_json::to_value(&schema).unwrap();
    // `many` Rel omits default `cardinality`, `opt` and `one` include it.
    let many_ty = &val["structs"][0]["fields"][5]["type"];
    assert!(many_ty.get("cardinality").is_none());
    assert_eq!(
        val["structs"][0]["fields"][6]["type"]["cardinality"],
        "optional"
    );
    assert_eq!(val["structs"][0]["fields"][7]["type"]["cardinality"], "one");
    assert!(val["queries"][0].get("doc").is_none());

    let back: InterfaceSchema = serde_json::from_value(val).unwrap();
    assert_eq!(back, schema);

    // Omitting `modifications` defaults to empty vec.
    let legacy: InterfaceSchema = serde_json::from_value(json!({
        "format_version": 0,
        "dialect": "sqlite",
        "content_hash": "abc",
        "structs": [],
        "enums": [],
        "queries": []
    }))
    .unwrap();
    assert!(legacy.modifications.is_empty());
}

#[test]
fn rel_graph_serde_round_trip_and_defaults() {
    let rt = rec_type(&[("id", Type::int())]);
    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "t".to_string(),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred: lit_bool(true),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(0),
                    proj: row_expr(0, rt.clone()),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(3),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Inner,
                    left: RelId(2),
                    right: RelId(0),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: Some(eq_expr(col(0, "id", Type::int()), col(1, "id", Type::int()))),
                    proj: None,
                    merged_keys: vec![("id".to_string(), Type::int())],
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(4),
                kind: RelNodeKind::GroupBy {
                    input: RelId(3),
                    row: RowId(0),
                    keys: vec!["id".to_string()],
                    proj: row_expr(0, rt.clone()),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(5),
                kind: RelNodeKind::Aggregate {
                    input: RelId(4),
                    row: RowId(0),
                    proj: rec_lit(vec![("id", lit_int(1))]),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(6),
                kind: RelNodeKind::Window {
                    input: RelId(5),
                    row: RowId(0),
                    partition_by: vec![],
                    order_by: vec![],
                    frame: Some(WindowFrame {
                        mode: WindowFrameMode::Range,
                        start: WindowFrameBound::Preceding(1),
                        end: WindowFrameBound::Following(2),
                    }),
                    proj: row_expr(0, rt.clone()),
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(7),
                kind: RelNodeKind::Sort {
                    input: RelId(6),
                    keys: vec![SortKeyIr {
                        field: "id".to_string(),
                        dir: SortDir::Asc,
                        unknowns: UnknownsOrder::Last,
                    }],
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(8),
                kind: RelNodeKind::Limit {
                    input: RelId(7),
                    count: 5,
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(9),
                kind: RelNodeKind::Offset {
                    input: RelId(8),
                    count: 1,
                },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(10),
                kind: RelNodeKind::Distinct { input: RelId(9) },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(11),
                kind: RelNodeKind::SetOp {
                    kind: SetOpKind::Except,
                    left: RelId(10),
                    right: RelId(0),
                },
                row_type: rt.clone(),
            },
        ],
        root: RelId(11),
        row_lock: Some(RowLock {
            mode: RowLockMode::Share,
            wait: RowLockWait::SkipLocked,
        }),
    };

    let json_str = serde_json::to_string(&graph).unwrap();
    let back: RelGraph = serde_json::from_str(&json_str).unwrap();
    assert_eq!(back, graph);

    // RowLock without `wait` defaults to Wait; RelGraph without `row_lock` defaults to None.
    let lock: RowLock = serde_json::from_value(json!({"mode": "Update"})).unwrap();
    assert_eq!(
        lock,
        RowLock {
            mode: RowLockMode::Update,
            wait: RowLockWait::Wait,
        }
    );
    let legacy_graph: RelGraph = serde_json::from_value(json!({
        "nodes": [],
        "root": 0
    }))
    .unwrap();
    assert_eq!(legacy_graph.row_lock, None);
}

#[test]
fn mod_plan_serde_round_trip_all_variants() {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    let row_type = RecordType::new(fields);
    let sub_graph = RelGraph {
        nodes: vec![RelNode {
            id: RelId(0),
            kind: RelNodeKind::Scan {
                table: "src".to_string(),
            },
            row_type: Type::Record(row_type.clone()),
        }],
        root: RelId(0),
        row_lock: None,
    };

    let plans = vec![
        ModPlan {
            table: "t".to_string(),
            row_type: row_type.clone(),
            generated: Default::default(),
            kind: ModPlanKind::InsertValues {
                columns: vec!["id".to_string()],
                values: vec![lit_int(1)],
                on_conflict: Some(OnConflictClause {
                    target: vec!["id".to_string()],
                    action: OnConflictAction::DoUpdate {
                        existing_row: RowId(0),
                        excluded_row: RowId(1),
                        assignments: vec![("id".to_string(), col(1, "id", Type::int()))],
                    },
                }),
            },
            returning: Some(ReturningClause {
                row: RowId(0),
                proj: row_expr(0, Type::Record(row_type.clone())),
                row_type: Type::Record(row_type.clone()),
                cardinality: RowCardinality::Many,
            }),
        },
        ModPlan {
            table: "t".to_string(),
            row_type: row_type.clone(),
            generated: Default::default(),
            kind: ModPlanKind::InsertMany {
                columns: vec!["id".to_string()],
                rows: vec![],
                on_conflict: Some(OnConflictClause {
                    target: vec![],
                    action: OnConflictAction::DoNothing,
                }),
            },
            returning: None,
        },
        ModPlan {
            table: "t".to_string(),
            row_type: row_type.clone(),
            generated: Default::default(),
            kind: ModPlanKind::InsertRel {
                columns: vec!["id".to_string()],
                source: sub_graph.clone(),
                on_conflict: None,
            },
            returning: None,
        },
        ModPlan {
            table: "t".to_string(),
            row_type: row_type.clone(),
            generated: Default::default(),
            kind: ModPlanKind::Update {
                predicates: vec![(RowId(0), lit_bool(true))],
                exists_filters: vec![ModExistsFilter {
                    positive: true,
                    source: sub_graph.clone(),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: lit_bool(true),
                }],
                from: Some(Box::new(ModUpdateFrom {
                    source: sub_graph.clone(),
                    source_row: RowId(2),
                    pred: lit_bool(true),
                })),
                assignments: vec![("id".to_string(), lit_int(2))],
                row: RowId(0),
            },
            returning: None,
        },
        ModPlan {
            table: "t".to_string(),
            row_type: row_type.clone(),
            generated: Default::default(),
            kind: ModPlanKind::Delete {
                predicates: vec![(RowId(0), lit_bool(false))],
                exists_filters: vec![ModExistsFilter {
                    positive: false,
                    source: sub_graph,
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: lit_bool(true),
                }],
            },
            returning: None,
        },
    ];

    for plan in plans {
        let s = serde_json::to_string(&plan).unwrap();
        let back: ModPlan = serde_json::from_str(&s).unwrap();
        assert_eq!(back, plan);
    }

    // Also verify skip_serializing_if omits `on_conflict` when None.
    let minimal_insert = ModPlan {
        table: "t".to_string(),
        row_type,
        generated: Default::default(),
        kind: ModPlanKind::InsertValues {
            columns: vec!["id".to_string()],
            values: vec![lit_int(1)],
            on_conflict: None,
        },
        returning: None,
    };
    let val = serde_json::to_value(&minimal_insert).unwrap();
    assert!(val["kind"]["InsertValues"].get("on_conflict").is_none());
}

#[test]
fn compiled_test_plan_and_misc_ops_round_trip() {
    let plan = CompiledTestPlan {
        module: empty_module(),
        dbs: vec![CompiledTestDb {
            id: 0,
            module: vec!["m".to_string()],
            suite: "s".to_string(),
            name: "base".to_string(),
            parent: None,
            seeds: vec![CompiledSeedTable {
                table: "t".to_string(),
                rows: vec![vec![(
                    "id".to_string(),
                    ExprIr {
                        kind: ExprIrKind::Literal(Literal::Int(1)),
                        ty: Type::int(),
                    },
                )]],
            }],
        }],
        suites: vec![CompiledTestSuite {
            module: vec!["m".to_string()],
            name: "s".to_string(),
            tests: vec![CompiledTest {
                name: "case1".to_string(),
                db: Some(0),
                named_params: vec![],
                param: PatternIr::Wildcard,
                param_type: Type::Unit,
                body: BlockIr {
                    stmts: vec![StmtIr::Expr(ExprIr {
                        kind: ExprIrKind::Assert {
                            kind: AssertKind::BagEq,
                            args: vec![ExprIr {
                                kind: ExprIrKind::Builtin(BuiltinFn::Len),
                                ty: Type::int(),
                            }],
                            message: None,
                        },
                        ty: Type::Unit,
                    })],
                    tail: None,
                    ty: Type::Unit,
                },
                locals: vec![LocalDef {
                    id: LocalId(0),
                    name: "x".to_string(),
                    ty: Type::int(),
                    mutable: false,
                    escaped: false,
                }],
                cases: vec![CompiledTestCase {
                    label: "first".to_string(),
                    args: vec![],
                }],
            }],
        }],
    };
    let back: CompiledTestPlan =
        serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
    assert_eq!(back, plan);

    let cb = QueryCallbackIr {
        param: QueryParamIr::Wildcard,
        param_type: Type::Unit,
        body: lit_int(0),
        captures: vec![CaptureIr {
            index: 0,
            local: LocalId(0),
            path: vec![PathStep::Field("a".to_string()), PathStep::TupleIndex(0), PathStep::Deref],
            kind: CaptureKind::Scalar,
            ty: Type::int(),
        }],
    };
    assert_eq!(
        serde_json::from_str::<QueryCallbackIr>(&serde_json::to_string(&cb).unwrap()).unwrap(),
        cb
    );

    assert_eq!(
        ParamShape::from_value(&ParamValue::Scalar(1)),
        ParamShape::Scalar
    );
    assert_eq!(
        ParamShape::from_value(&ParamValue::<i32>::Unknown),
        ParamShape::Scalar
    );
    assert_eq!(
        ParamShape::from_value(&ParamValue::List(vec![Some(1), None, Some(3)])),
        ParamShape::List(3)
    );
    assert_eq!(
        UnknownsOrder::default_for(SortDir::Asc),
        UnknownsOrder::Last
    );
    assert_eq!(
        UnknownsOrder::default_for(SortDir::Desc),
        UnknownsOrder::First
    );
    assert_eq!(BinOp::Coalesce.to_string(), "??");
    assert_eq!(UnOp::Not.to_string(), "!");
    assert!(BinOp::Add.is_arithmetic() && !BinOp::Eq.is_arithmetic());
    assert!(BinOp::Eq.is_equality() && BinOp::Eq.is_comparison());
    assert!(BinOp::Lt.is_ordering() && !BinOp::Lt.is_equality());
    assert!(BinOp::And.is_logical() && BinOp::Or.is_logical());
}

// ---------------------------------------------------------------------------
// WindowFrame::to_sql & WindowFnKind::sql_name
// ---------------------------------------------------------------------------

#[test]
fn window_frame_to_sql_and_has_offset_edge_cases() {
    let cases = [
        (
            WindowFrameMode::Rows,
            WindowFrameBound::UnboundedPreceding,
            WindowFrameBound::CurrentRow,
            "ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
            false,
        ),
        (
            WindowFrameMode::Range,
            WindowFrameBound::UnboundedPreceding,
            WindowFrameBound::UnboundedFollowing,
            "RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
            false,
        ),
        (
            WindowFrameMode::Rows,
            WindowFrameBound::CurrentRow,
            WindowFrameBound::CurrentRow,
            "ROWS BETWEEN CURRENT ROW AND CURRENT ROW",
            false,
        ),
        (
            WindowFrameMode::Rows,
            WindowFrameBound::CurrentRow,
            WindowFrameBound::UnboundedFollowing,
            "ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            false,
        ),
        (
            WindowFrameMode::Rows,
            WindowFrameBound::Preceding(0),
            WindowFrameBound::Following(0),
            "ROWS BETWEEN 0 PRECEDING AND 0 FOLLOWING",
            true,
        ),
        (
            WindowFrameMode::Range,
            WindowFrameBound::Preceding(u64::MAX),
            WindowFrameBound::CurrentRow,
            "RANGE BETWEEN 18446744073709551615 PRECEDING AND CURRENT ROW",
            true,
        ),
        (
            WindowFrameMode::Rows,
            WindowFrameBound::CurrentRow,
            WindowFrameBound::Following(5),
            "ROWS BETWEEN CURRENT ROW AND 5 FOLLOWING",
            true,
        ),
        (
            WindowFrameMode::Range,
            WindowFrameBound::Following(2),
            WindowFrameBound::Preceding(1),
            "RANGE BETWEEN 2 FOLLOWING AND 1 PRECEDING",
            true,
        ),
    ];

    for (mode, start, end, expected_sql, expected_offset) in cases {
        let frame = WindowFrame { mode, start, end };
        assert_eq!(frame.to_sql(), expected_sql);
        assert_eq!(frame.has_offset(), expected_offset, "{expected_sql}");
        let rt: WindowFrame =
            serde_json::from_str(&serde_json::to_string(&frame).unwrap()).unwrap();
        assert_eq!(rt, frame);
    }

    let fn_cases = [
        (WindowFnKind::RowNumber, "ROW_NUMBER"),
        (WindowFnKind::Rank, "RANK"),
        (WindowFnKind::DenseRank, "DENSE_RANK"),
        (WindowFnKind::Ntile, "NTILE"),
        (WindowFnKind::PercentRank, "PERCENT_RANK"),
        (WindowFnKind::CumeDist, "CUME_DIST"),
        (WindowFnKind::Lag, "LAG"),
        (WindowFnKind::Lead, "LEAD"),
        (WindowFnKind::FirstValue, "FIRST_VALUE"),
        (WindowFnKind::LastValue, "LAST_VALUE"),
        (WindowFnKind::NthValue, "NTH_VALUE"),
    ];
    for (kind, name) in fn_cases {
        assert_eq!(kind.sql_name(), name);
    }
}

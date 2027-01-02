use rpcql_core::{
    ExprIr, ExprIrKind, InsertSourceIr, InterfaceMod, InterfaceModReturn, InterfaceSchema,
    InterfaceType, Literal, ModPlan, ModPlanKind, RecordType, ReturningClause, RowCardinality,
    RowId, ScalarIr, ScalarIrKind, Type,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn sample_row_type() -> RecordType {
    RecordType::new(BTreeMap::from([("id".to_string(), Type::int())]))
}

fn sample_returning(cardinality: RowCardinality) -> ReturningClause {
    let row_ty = Type::Record(sample_row_type());
    ReturningClause {
        row: RowId(0),
        proj: ScalarIr {
            kind: ScalarIrKind::Col {
                row: RowId(0),
                field: "id".to_string(),
            },
            ty: Type::int(),
        },
        row_type: row_ty,
        cardinality,
    }
}

#[test]
fn row_cardinality_is_many() {
    assert!(RowCardinality::Many.is_many());
    assert!(!RowCardinality::Optional.is_many());
    assert!(!RowCardinality::One.is_many());
    assert_eq!(RowCardinality::default(), RowCardinality::Many);
}

#[test]
fn type_row_cardinality_and_mod_return_row_helpers() {
    let row = Type::Record(sample_row_type());

    let rel = Type::Rel(Box::new(row.clone()));
    let first = Type::First(Box::new(row.clone()));
    let one = Type::One(Box::new(row.clone()));
    let mod_rel = Type::Mod(Box::new(rel.clone()));
    let mod_first = Type::Mod(Box::new(first.clone()));
    let mod_one = Type::Mod(Box::new(one.clone()));
    let mod_int = Type::Mod(Box::new(Type::int()));
    let maybe_rel = Type::maybe(rel.clone());

    assert_eq!(
        rel.row_cardinality_and_type(),
        Some((RowCardinality::Many, &row))
    );
    assert_eq!(
        first.row_cardinality_and_type(),
        Some((RowCardinality::Optional, &row))
    );
    assert_eq!(
        one.row_cardinality_and_type(),
        Some((RowCardinality::One, &row))
    );
    assert_eq!(mod_rel.row_cardinality_and_type(), None);
    assert_eq!(mod_int.row_cardinality_and_type(), None);
    assert_eq!(maybe_rel.row_cardinality_and_type(), None);
    assert_eq!(row.row_cardinality_and_type(), None);
    assert_eq!(Type::int().row_cardinality_and_type(), None);

    assert_eq!(mod_rel.mod_return_row(), Some((RowCardinality::Many, &row)));
    assert_eq!(
        mod_first.mod_return_row(),
        Some((RowCardinality::Optional, &row))
    );
    assert_eq!(mod_one.mod_return_row(), Some((RowCardinality::One, &row)));
    assert_eq!(mod_int.mod_return_row(), None);
    assert_eq!(rel.mod_return_row(), None);
    assert_eq!(first.mod_return_row(), None);
    assert_eq!(one.mod_return_row(), None);
    assert_eq!(Type::int().mod_return_row(), None);
}

#[test]
fn mod_plan_noop_constructor_and_serde_roundtrip() {
    let plan = ModPlan::noop();
    assert!(plan.table.is_empty());
    assert_eq!(plan.row_type, RecordType::empty());
    assert!(plan.generated.is_empty());
    assert_eq!(plan.kind, ModPlanKind::Noop);
    assert!(plan.returning.is_none());

    let kind_json = serde_json::to_value(&ModPlanKind::Noop).unwrap();
    let kind_back: ModPlanKind = serde_json::from_value(kind_json).unwrap();
    assert_eq!(kind_back, ModPlanKind::Noop);

    let plan_json = serde_json::to_string(&plan).unwrap();
    let plan_back: ModPlan = serde_json::from_str(&plan_json).unwrap();
    assert_eq!(plan_back, plan);

    let with_meta = ModPlan {
        table: "users".to_string(),
        row_type: sample_row_type(),
        generated: BTreeSet::new(),
        kind: ModPlanKind::Noop,
        returning: None,
    };
    let back: ModPlan = serde_json::from_str(&serde_json::to_string(&with_meta).unwrap()).unwrap();
    assert_eq!(back, with_meta);
}

#[test]
fn returning_clause_cardinality_serde_omit_and_roundtrip() {
    let many = sample_returning(RowCardinality::Many);
    let many_val = serde_json::to_value(&many).unwrap();
    assert!(
        many_val.get("cardinality").is_none(),
        "expected `cardinality` omitted for Many, got {many_val}"
    );
    let many_back: ReturningClause = serde_json::from_value(many_val).unwrap();
    assert_eq!(many_back, many);

    for (card, expected_str) in [
        (RowCardinality::Optional, "optional"),
        (RowCardinality::One, "one"),
    ] {
        let clause = sample_returning(card);
        let val = serde_json::to_value(&clause).unwrap();
        assert_eq!(val["cardinality"], Value::String(expected_str.to_string()));
        let back: ReturningClause = serde_json::from_value(val).unwrap();
        assert_eq!(back, clause);
    }
}

#[test]
fn interface_mod_return_cardinality_serde_omit_and_roundtrip() {
    let fields = BTreeMap::from([(
        "id".to_string(),
        InterfaceType::Scalar {
            name: "int".to_string(),
        },
    )]);

    let schema = InterfaceSchema {
        format_version: 0,
        dialect: "mock".to_string(),
        content_hash: "hash".to_string(),
        structs: vec![],
        enums: vec![],
        queries: vec![],
        modifications: vec![
            InterfaceMod {
                module: vec![],
                name: "m_count".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Count,
            },
            InterfaceMod {
                module: vec![],
                name: "m_many".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Rows {
                    fields: fields.clone(),
                    cardinality: RowCardinality::Many,
                },
            },
            InterfaceMod {
                module: vec![],
                name: "m_opt".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Rows {
                    fields: fields.clone(),
                    cardinality: RowCardinality::Optional,
                },
            },
            InterfaceMod {
                module: vec![],
                name: "m_one".to_string(),
                doc: None,
                params: vec![],
                returns: InterfaceModReturn::Rows {
                    fields,
                    cardinality: RowCardinality::One,
                },
            },
        ],
    };

    let val = serde_json::to_value(&schema).unwrap();
    let mods = val["modifications"].as_array().unwrap();
    assert!(mods[1]["returns"].get("cardinality").is_none());
    assert_eq!(mods[2]["returns"]["cardinality"], json!("optional"));
    assert_eq!(mods[3]["returns"]["cardinality"], json!("one"));

    let back: InterfaceSchema = serde_json::from_value(val).unwrap();
    assert_eq!(back, schema);
}

#[test]
fn insert_source_struct_and_expr_ir_mod_noop_serde_roundtrip() {
    let source = InsertSourceIr::Struct {
        expr: Box::new(ExprIr {
            kind: ExprIrKind::Literal(Literal::Int(1)),
            ty: Type::int(),
        }),
        columns: vec![
            ("id".to_string(), Type::int()),
            ("note".to_string(), Type::maybe(Type::scalar("string"))),
        ],
    };
    let source_json = serde_json::to_string(&source).unwrap();
    let source_back: InsertSourceIr = serde_json::from_str(&source_json).unwrap();
    assert_eq!(source_back, source);

    let noop_expr = ExprIr {
        kind: ExprIrKind::ModNoop,
        ty: Type::Mod(Box::new(Type::int())),
    };
    let noop_json = serde_json::to_string(&noop_expr).unwrap();
    let noop_back: ExprIr = serde_json::from_str(&noop_json).unwrap();
    assert_eq!(noop_back, noop_expr);
}

use rpcql_core::{
    CompiledModule, EnumId, EnumVariantKind, InterfaceEnum, InterfaceField, InterfaceMod,
    InterfaceModReturn, InterfaceQuery, InterfaceRecordType, InterfaceSchema, InterfaceStruct,
    InterfaceType, InterfaceVariant, InterfaceVariantKind, RowCardinality, StructId, Type,
    FORMAT_VERSION,
};
use std::collections::BTreeSet;

/// Builds the exported `InterfaceSchema` (with `format_version: 0`) containing all
/// `query` entry points and the transitively referenced `struct` and `enum` definitions.
pub fn build_interface(module: &CompiledModule) -> InterfaceSchema {
    let mut reachable_structs = BTreeSet::new();
    let mut reachable_enums = BTreeSet::new();

    for q in &module.queries {
        for (_, ty) in &q.named_params {
            collect_reachable(ty, module, &mut reachable_structs, &mut reachable_enums);
        }
        collect_reachable(
            &q.return_type,
            module,
            &mut reachable_structs,
            &mut reachable_enums,
        );
    }
    for m in &module.modifications {
        for (_, ty) in &m.named_params {
            collect_reachable(ty, module, &mut reachable_structs, &mut reachable_enums);
        }
        collect_reachable(
            &m.return_type,
            module,
            &mut reachable_structs,
            &mut reachable_enums,
        );
    }

    let structs = module
        .structs
        .iter()
        .filter(|s| reachable_structs.contains(&s.id))
        .map(|s| InterfaceStruct {
            module: s.module.clone(),
            name: s.name.clone(),
            type_params: s.type_params.clone(),
            doc: s.doc.clone(),
            fields: s
                .fields
                .iter()
                .map(|f| InterfaceField {
                    name: f.name.clone(),
                    ty: to_interface_type(&f.ty, module),
                    doc: f.doc.clone(),
                })
                .collect(),
        })
        .collect();

    let enums = module
        .enums
        .iter()
        .filter(|e| reachable_enums.contains(&e.id))
        .map(|e| InterfaceEnum {
            module: e.module.clone(),
            name: e.name.clone(),
            type_params: e.type_params.clone(),
            doc: e.doc.clone(),
            variants: e
                .variants
                .iter()
                .map(|v| InterfaceVariant {
                    name: v.name.clone(),
                    doc: v.doc.clone(),
                    kind: match &v.kind {
                        EnumVariantKind::Unit => InterfaceVariantKind::Unit,
                        EnumVariantKind::Tuple(ts) => InterfaceVariantKind::Tuple {
                            fields: ts.iter().map(|t| to_interface_type(t, module)).collect(),
                        },
                        EnumVariantKind::Struct(fs) => InterfaceVariantKind::Struct {
                            fields: fs
                                .iter()
                                .map(|f| InterfaceField {
                                    name: f.name.clone(),
                                    ty: to_interface_type(&f.ty, module),
                                    doc: f.doc.clone(),
                                })
                                .collect(),
                        },
                    },
                })
                .collect(),
        })
        .collect();

    let queries = module
        .queries
        .iter()
        .map(|q| {
            let (returns, return_type) = match &q.return_type {
                Type::Rel(inner) if matches!(inner.as_ref(), Type::Record(_)) => {
                    let Type::Record(r) = inner.as_ref() else {
                        unreachable!()
                    };
                    (
                        InterfaceRecordType {
                            fields: r
                                .fields
                                .iter()
                                .map(|(k, v)| (k.clone(), to_interface_type(v, module)))
                                .collect(),
                        },
                        None,
                    )
                }
                other => (
                    InterfaceRecordType {
                        fields: Default::default(),
                    },
                    Some(to_interface_type(other, module)),
                ),
            };
            InterfaceQuery {
                module: q.module.clone(),
                name: q.name.rsplit("::").next().unwrap_or(&q.name).to_string(),
                doc: q.doc.clone(),
                params: q
                    .named_params
                    .iter()
                    .map(|(name, ty)| InterfaceField {
                        name: name.clone(),
                        ty: to_interface_type(ty, module),
                        doc: None,
                    })
                    .collect(),
                returns,
                return_type,
            }
        })
        .collect();

    let modifications = module
        .modifications
        .iter()
        .map(|m| {
            let returns = match &m.return_type {
                Type::Mod(inner) => match inner.as_ref() {
                    Type::Rel(rel_inner) => match rel_inner.as_ref() {
                        Type::Record(r) => InterfaceModReturn::Rows {
                            fields: r
                                .fields
                                .iter()
                                .map(|(k, v)| (k.clone(), to_interface_type(v, module)))
                                .collect(),
                        },
                        _ => InterfaceModReturn::Rows {
                            fields: Default::default(),
                        },
                    },
                    _ => InterfaceModReturn::Count,
                },
                _ => InterfaceModReturn::Count,
            };
            InterfaceMod {
                module: m.module.clone(),
                name: m.name.rsplit("::").next().unwrap_or(&m.name).to_string(),
                doc: m.doc.clone(),
                params: m
                    .named_params
                    .iter()
                    .map(|(name, ty)| InterfaceField {
                        name: name.clone(),
                        ty: to_interface_type(ty, module),
                        doc: None,
                    })
                    .collect(),
                returns,
            }
        })
        .collect();

    let content_hash = module
        .content_hash()
        .expect("CompiledModule serialization is infallible");

    InterfaceSchema {
        format_version: FORMAT_VERSION,
        dialect: module.dialect.clone(),
        content_hash,
        structs,
        enums,
        queries,
        modifications,
    }
}

fn collect_reachable(
    ty: &Type,
    module: &CompiledModule,
    structs: &mut BTreeSet<StructId>,
    enums: &mut BTreeSet<EnumId>,
) {
    match ty {
        Type::Scalar(_) | Type::Unit | Type::TypeParam { .. } => {}
        Type::Maybe(t)
        | Type::List(t)
        | Type::Rel(t)
        | Type::First(t)
        | Type::One(t)
        | Type::Mod(t)
        | Type::Ptr(t) => {
            collect_reachable(t, module, structs, enums);
        }
        Type::Tuple(ts) => {
            for t in ts {
                collect_reachable(t, module, structs, enums);
            }
        }
        Type::Struct { id, args, .. } => {
            for a in args {
                collect_reachable(a, module, structs, enums);
            }
            if structs.insert(*id) {
                if let Some(def) = module.structs.iter().find(|s| s.id == *id) {
                    for f in &def.fields {
                        collect_reachable(&f.ty, module, structs, enums);
                    }
                }
            }
        }
        Type::Enum { id, args, .. } => {
            for a in args {
                collect_reachable(a, module, structs, enums);
            }
            if enums.insert(*id) {
                if let Some(def) = module.enums.iter().find(|e| e.id == *id) {
                    for v in &def.variants {
                        match &v.kind {
                            EnumVariantKind::Unit => {}
                            EnumVariantKind::Tuple(ts) => {
                                for t in ts {
                                    collect_reachable(t, module, structs, enums);
                                }
                            }
                            EnumVariantKind::Struct(fs) => {
                                for f in fs {
                                    collect_reachable(&f.ty, module, structs, enums);
                                }
                            }
                        }
                    }
                }
            }
        }
        Type::Record(r) => {
            for v in r.fields.values() {
                collect_reachable(v, module, structs, enums);
            }
        }
        Type::Fn { param, ret } | Type::Callback { param, ret } => {
            collect_reachable(param, module, structs, enums);
            collect_reachable(ret, module, structs, enums);
        }
    }
}

fn to_interface_type(ty: &Type, module: &CompiledModule) -> InterfaceType {
    match ty {
        Type::Scalar(s) => InterfaceType::Scalar { name: s.0.clone() },
        Type::Maybe(t) => InterfaceType::Maybe {
            inner: Box::new(to_interface_type(t, module)),
        },
        Type::List(t) => InterfaceType::List {
            inner: Box::new(to_interface_type(t, module)),
        },
        Type::Unit => InterfaceType::Unit,
        Type::Tuple(ts) => InterfaceType::Tuple {
            items: ts.iter().map(|t| to_interface_type(t, module)).collect(),
        },
        Type::Struct { id, name, args } => {
            let mod_path = module
                .structs
                .iter()
                .find(|s| s.id == *id)
                .map(|s| s.module.clone())
                .unwrap_or_default();
            InterfaceType::Struct {
                module: mod_path,
                name: name.clone(),
                args: args.iter().map(|t| to_interface_type(t, module)).collect(),
            }
        }
        Type::Enum { id, name, args } => {
            let mod_path = module
                .enums
                .iter()
                .find(|e| e.id == *id)
                .map(|e| e.module.clone())
                .unwrap_or_default();
            InterfaceType::Enum {
                module: mod_path,
                name: name.clone(),
                args: args.iter().map(|t| to_interface_type(t, module)).collect(),
            }
        }
        Type::TypeParam { name, .. } => InterfaceType::TypeParam { name: name.clone() },
        Type::Record(r) => InterfaceType::Record {
            fields: r
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), to_interface_type(v, module)))
                .collect(),
        },
        Type::Rel(inner) => interface_rel(inner, RowCardinality::Many, module),
        Type::First(inner) => interface_rel(inner, RowCardinality::Optional, module),
        Type::One(inner) => interface_rel(inner, RowCardinality::One, module),
        // Fns, callbacks, mods, and pointers do not appear inside RPC interfaces.
        other => InterfaceType::Scalar {
            name: other.to_string(),
        },
    }
}

fn interface_rel(
    inner: &Type,
    cardinality: RowCardinality,
    module: &CompiledModule,
) -> InterfaceType {
    let row = match inner {
        Type::Record(r) => r
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), to_interface_type(v, module)))
            .collect(),
        _ => Default::default(),
    };
    InterfaceType::Rel { row, cardinality }
}

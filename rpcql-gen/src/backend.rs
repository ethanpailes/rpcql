use crate::config::Config;
use crate::interface::{
    InterfaceModReturn, InterfaceSchema, InterfaceType, InterfaceVariantKind,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub struct GenContext<'a> {
    pub module_name: &'a str,
    pub client_name_override: Option<&'a str>,
    pub package_name_override: Option<&'a str>,
    /// The interface slice being generated (equals `all_interface` in single-module mode).
    pub interface: &'a InterfaceSchema,
    /// The full compiled interface across all modules (used for cross-module type lookups).
    pub all_interface: &'a InterfaceSchema,
    /// Current module path (`&[]` for root or single-module mode).
    pub current_module: &'a [String],
    /// When set (in multi-module mode for SQLite/MySQL), reference this expression instead of
    /// embedding the full `module_json` literal directly in the module file.
    pub shared_module_expr: Option<&'a str>,
    /// Go import path prefix pointing to the root generated output directory (e.g. `example.com/app/internal/rpcql`).
    pub go_import_prefix: Option<&'a str>,
    /// Raw `.rpcqlc` JSON (used by embedded backends like SQLite/MySQL).
    pub module_json: Option<&'a str>,
    pub driver: &'a str,
    pub pg_schema: &'a str,
    pub config: &'a Config,
}

impl GenContext<'_> {
    /// Returns true if the current module slice contains any `query` or `modify` entrypoints.
    pub fn has_entries(&self) -> bool {
        !self.interface.queries.is_empty() || !self.interface.modifications.is_empty()
    }
}

pub trait LanguageBackend {
    fn name(&self) -> &'static str;
    fn default_driver(&self, dialect: &str) -> Result<&'static str, String>;
    fn validate_driver(&self, dialect: &str, driver: &str) -> Result<(), String>;
    fn generate(&self, ctx: &GenContext<'_>) -> Result<String, String>;
    fn generate_multi(&self, ctx: &GenContext<'_>) -> Result<BTreeMap<PathBuf, String>, String>;
}

/// Partition of an [`InterfaceSchema`] by module path.
pub struct ModulePartition {
    /// Every module path that owns at least one item, plus any ancestor namespace directory
    /// (which may have an empty `InterfaceSchema`). Always contains `vec![]`.
    pub modules: BTreeMap<Vec<String>, InterfaceSchema>,
    /// Immediate child segment names for each module path that has submodules.
    pub children: BTreeMap<Vec<String>, BTreeSet<String>>,
}

impl ModulePartition {
    pub fn has_children(&self, path: &[String]) -> bool {
        self.children.get(path).is_some_and(|c| !c.is_empty())
    }
}

pub fn empty_slice(base: &InterfaceSchema) -> InterfaceSchema {
    InterfaceSchema {
        format_version: base.format_version,
        dialect: base.dialect.clone(),
        content_hash: base.content_hash.clone(),
        structs: Vec::new(),
        enums: Vec::new(),
        queries: Vec::new(),
        modifications: Vec::new(),
    }
}

pub fn partition_modules(interface: &InterfaceSchema) -> ModulePartition {
    let mut modules: BTreeMap<Vec<String>, InterfaceSchema> = BTreeMap::new();
    let mut children: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();

    modules
        .entry(Vec::new())
        .or_insert_with(|| empty_slice(interface));

    fn ensure_path(
        path: &[String],
        interface: &InterfaceSchema,
        modules: &mut BTreeMap<Vec<String>, InterfaceSchema>,
        children: &mut BTreeMap<Vec<String>, BTreeSet<String>>,
    ) {
        for len in 1..=path.len() {
            let prefix = path[..len].to_vec();
            let parent = path[..len - 1].to_vec();
            let child = path[len - 1].clone();
            modules
                .entry(prefix)
                .or_insert_with(|| empty_slice(interface));
            children.entry(parent).or_default().insert(child);
        }
    }

    for s in &interface.structs {
        ensure_path(&s.module, interface, &mut modules, &mut children);
        modules.get_mut(&s.module).unwrap().structs.push(s.clone());
    }
    for e in &interface.enums {
        ensure_path(&e.module, interface, &mut modules, &mut children);
        modules.get_mut(&e.module).unwrap().enums.push(e.clone());
    }
    for q in &interface.queries {
        ensure_path(&q.module, interface, &mut modules, &mut children);
        modules.get_mut(&q.module).unwrap().queries.push(q.clone());
    }
    for m in &interface.modifications {
        ensure_path(&m.module, interface, &mut modules, &mut children);
        modules
            .get_mut(&m.module)
            .unwrap()
            .modifications
            .push(m.clone());
    }

    ModulePartition { modules, children }
}

pub fn is_empty_slice(schema: &InterfaceSchema) -> bool {
    schema.structs.is_empty()
        && schema.enums.is_empty()
        && schema.queries.is_empty()
        && schema.modifications.is_empty()
}

pub fn has_entries(schema: &InterfaceSchema) -> bool {
    !schema.queries.is_empty() || !schema.modifications.is_empty()
}

/// Collects all foreign module paths (`module != current`) referenced by any struct/enum type
/// inside `schema`.
pub fn collect_foreign_modules(
    schema: &InterfaceSchema,
    current: &[String],
) -> BTreeSet<Vec<String>> {
    let mut out = BTreeSet::new();
    for s in &schema.structs {
        for f in &s.fields {
            visit_type_modules(&f.ty, current, &mut out);
        }
    }
    for e in &schema.enums {
        for v in &e.variants {
            match &v.kind {
                InterfaceVariantKind::Unit => {}
                InterfaceVariantKind::Tuple { fields } => {
                    for t in fields {
                        visit_type_modules(t, current, &mut out);
                    }
                }
                InterfaceVariantKind::Struct { fields } => {
                    for f in fields {
                        visit_type_modules(&f.ty, current, &mut out);
                    }
                }
            }
        }
    }
    for q in &schema.queries {
        for p in &q.params {
            visit_type_modules(&p.ty, current, &mut out);
        }
        for t in q.returns.fields.values() {
            visit_type_modules(t, current, &mut out);
        }
        if let Some(rt) = &q.return_type {
            visit_type_modules(rt, current, &mut out);
        }
    }
    for m in &schema.modifications {
        for p in &m.params {
            visit_type_modules(&p.ty, current, &mut out);
        }
        if let InterfaceModReturn::Rows { fields, .. } = &m.returns {
            for t in fields.values() {
                visit_type_modules(t, current, &mut out);
            }
        }
    }
    out
}

fn visit_type_modules(ty: &InterfaceType, current: &[String], out: &mut BTreeSet<Vec<String>>) {
    match ty {
        InterfaceType::Scalar { .. } | InterfaceType::Unit | InterfaceType::TypeParam { .. } => {}
        InterfaceType::Record { fields } | InterfaceType::Rel { row: fields, .. } => {
            for f in fields.values() {
                visit_type_modules(f, current, out);
            }
        }
        InterfaceType::Maybe { inner } | InterfaceType::List { inner } => {
            visit_type_modules(inner, current, out);
        }
        InterfaceType::Tuple { items } => {
            for it in items {
                visit_type_modules(it, current, out);
            }
        }
        InterfaceType::Struct { module, args, .. } | InterfaceType::Enum { module, args, .. } => {
            if module.as_slice() != current {
                out.insert(module.clone());
            }
            for a in args {
                visit_type_modules(a, current, out);
            }
        }
    }
}

pub fn pascal_case(s: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in s.chars() {
        if ch == '_' || ch == '-' || ch == ' ' {
            cap = true;
        } else if cap {
            out.extend(ch.to_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "Module".to_string()
    } else {
        out
    }
}

/// Deterministic identifier alias for an imported foreign module (e.g. `["a", "b"]` -> `_rpcql_mod_a_b`).
pub fn foreign_mod_alias(module: &[String]) -> String {
    if module.is_empty() {
        "_rpcql_mod_root".to_string()
    } else {
        format!("_rpcql_mod_{}", module.join("_"))
    }
}

/// Computes a POSIX-style relative path (without extension) from directory of `from_file`
/// (e.g. `["a", "b.ts"]`) to `to_file` (e.g. `["c", "d.ts"]`).
pub fn relative_posix_path(from_file: &str, to_file: &str) -> String {
    let from_parts: Vec<&str> = from_file.split('/').collect();
    let to_parts: Vec<&str> = to_file.split('/').collect();
    let from_dir = &from_parts[..from_parts.len().saturating_sub(1)];
    let mut common = 0;
    while common < from_dir.len()
        && common < to_parts.len().saturating_sub(1)
        && from_dir[common] == to_parts[common]
    {
        common += 1;
    }
    let ups = from_dir.len() - common;
    let mut rel = Vec::new();
    if ups == 0 {
        rel.push(".");
    } else {
        for _ in 0..ups {
            rel.push("..");
        }
    }
    for part in &to_parts[common..] {
        rel.push(*part);
    }
    rel.join("/")
}

pub fn is_multi_module(interface: &InterfaceSchema) -> bool {
    interface.structs.iter().any(|s| !s.module.is_empty())
        || interface.enums.iter().any(|e| !e.module.is_empty())
        || interface.queries.iter().any(|q| !q.module.is_empty())
        || interface.modifications.iter().any(|m| !m.module.is_empty())
}

/// Rewrites every anonymous `InterfaceType::Record` and `InterfaceType::Rel` into a synthesized
/// named `InterfaceStruct` (with `output_only = true`), turning `Rel` into `List` (`Many`),
/// `Maybe` (`Optional`), or the bare struct (`One`). Plain `rel R` queries (`return_type: None`)
/// are left completely untouched.
pub fn normalize_interface(mut schema: InterfaceSchema) -> InterfaceSchema {
    use crate::interface::{InterfaceField, InterfaceStruct, RowCardinality};
    use std::collections::HashSet;

    let mut used: HashSet<(Vec<String>, String)> = HashSet::new();
    for s in &schema.structs {
        used.insert((s.module.clone(), s.name.clone()));
    }
    for e in &schema.enums {
        used.insert((e.module.clone(), e.name.clone()));
    }
    for q in &schema.queries {
        if q.return_type.is_none() {
            used.insert((q.module.clone(), format!("{}Row", pascal_case(&q.name))));
        }
    }
    for m in &schema.modifications {
        if matches!(m.returns, InterfaceModReturn::Rows { .. }) {
            used.insert((m.module.clone(), format!("{}Row", pascal_case(&m.name))));
        }
    }

    fn collect_type_params(ty: &InterfaceType, out: &mut HashSet<String>) {
        match ty {
            InterfaceType::TypeParam { name } => {
                out.insert(name.clone());
            }
            InterfaceType::Maybe { inner } | InterfaceType::List { inner } => {
                collect_type_params(inner, out);
            }
            InterfaceType::Tuple { items } => {
                for it in items {
                    collect_type_params(it, out);
                }
            }
            InterfaceType::Struct { args, .. } | InterfaceType::Enum { args, .. } => {
                for a in args {
                    collect_type_params(a, out);
                }
            }
            InterfaceType::Record { fields } | InterfaceType::Rel { row: fields, .. } => {
                for f in fields.values() {
                    collect_type_params(f, out);
                }
            }
            InterfaceType::Scalar { .. } | InterfaceType::Unit => {}
        }
    }

    let mut synthesized: Vec<InterfaceStruct> = Vec::new();
    let alloc_struct = |module: &[String],
                        hint: &str,
                        fields: &std::collections::BTreeMap<String, InterfaceType>,
                        scope_type_params: &[String],
                        used: &mut HashSet<(Vec<String>, String)>,
                        synthesized: &mut Vec<InterfaceStruct>|
     -> (String, Vec<InterfaceType>) {
        let base = format!("{hint}Row");
        let mut name = base.clone();
        let mut suffix = 2usize;
        while !used.insert((module.to_vec(), name.clone())) {
            name = format!("{base}{suffix}");
            suffix += 1;
        }
        let mut referenced = HashSet::new();
        for v in fields.values() {
            collect_type_params(v, &mut referenced);
        }
        let type_params: Vec<String> = scope_type_params
            .iter()
            .filter(|tp| referenced.contains(tp.as_str()))
            .cloned()
            .collect();
        let args: Vec<InterfaceType> = type_params
            .iter()
            .map(|tp| InterfaceType::TypeParam { name: tp.clone() })
            .collect();
        let field_list = fields
            .iter()
            .map(|(k, v)| InterfaceField {
                name: k.clone(),
                ty: v.clone(),
                doc: None,
            })
            .collect();
        synthesized.push(InterfaceStruct {
            module: module.to_vec(),
            name: name.clone(),
            type_params,
            doc: None,
            fields: field_list,
            output_only: true,
        });
        (name, args)
    };

    fn rewrite_type(
        ty: InterfaceType,
        module: &[String],
        hint: &str,
        scope_type_params: &[String],
        used: &mut HashSet<(Vec<String>, String)>,
        synthesized: &mut Vec<InterfaceStruct>,
        alloc: &impl Fn(
            &[String],
            &str,
            &std::collections::BTreeMap<String, InterfaceType>,
            &[String],
            &mut HashSet<(Vec<String>, String)>,
            &mut Vec<InterfaceStruct>,
        ) -> (String, Vec<InterfaceType>),
    ) -> (InterfaceType, bool) {
        match ty {
            InterfaceType::Record { fields } => {
                let mut norm_fields = std::collections::BTreeMap::new();
                for (k, v) in fields {
                    let sub_hint = format!("{hint}{}", pascal_case(&k));
                    let (nv, _) = rewrite_type(
                        v,
                        module,
                        &sub_hint,
                        scope_type_params,
                        used,
                        synthesized,
                        alloc,
                    );
                    norm_fields.insert(k, nv);
                }
                let (name, args) =
                    alloc(module, hint, &norm_fields, scope_type_params, used, synthesized);
                (
                    InterfaceType::Struct {
                        module: module.to_vec(),
                        name,
                        args,
                    },
                    true,
                )
            }
            InterfaceType::Rel { row, cardinality } => {
                let mut norm_row = std::collections::BTreeMap::new();
                for (k, v) in row {
                    let sub_hint = format!("{hint}{}", pascal_case(&k));
                    let (nv, _) = rewrite_type(
                        v,
                        module,
                        &sub_hint,
                        scope_type_params,
                        used,
                        synthesized,
                        alloc,
                    );
                    norm_row.insert(k, nv);
                }
                let (name, args) =
                    alloc(module, hint, &norm_row, scope_type_params, used, synthesized);
                let row_ty = InterfaceType::Struct {
                    module: module.to_vec(),
                    name,
                    args,
                };
                let wrapped = match cardinality {
                    RowCardinality::Many => InterfaceType::List {
                        inner: Box::new(row_ty),
                    },
                    RowCardinality::Optional => InterfaceType::Maybe {
                        inner: Box::new(row_ty),
                    },
                    RowCardinality::One => row_ty,
                };
                (wrapped, true)
            }
            InterfaceType::Maybe { inner } => {
                let (ni, had) = rewrite_type(
                    *inner,
                    module,
                    hint,
                    scope_type_params,
                    used,
                    synthesized,
                    alloc,
                );
                (
                    InterfaceType::Maybe {
                        inner: Box::new(ni),
                    },
                    had,
                )
            }
            InterfaceType::List { inner } => {
                let (ni, had) = rewrite_type(
                    *inner,
                    module,
                    hint,
                    scope_type_params,
                    used,
                    synthesized,
                    alloc,
                );
                (
                    InterfaceType::List {
                        inner: Box::new(ni),
                    },
                    had,
                )
            }
            InterfaceType::Tuple { items } => {
                let mut had_any = false;
                let new_items = items
                    .into_iter()
                    .enumerate()
                    .map(|(i, it)| {
                        let sub_hint = format!("{hint}{}", i + 1);
                        let (ni, had) = rewrite_type(
                            it,
                            module,
                            &sub_hint,
                            scope_type_params,
                            used,
                            synthesized,
                            alloc,
                        );
                        had_any |= had;
                        ni
                    })
                    .collect();
                (InterfaceType::Tuple { items: new_items }, had_any)
            }
            InterfaceType::Struct {
                module: sm,
                name,
                args,
            } => {
                let mut had_any = false;
                let new_args = args
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let sub_hint = if i == 0 {
                            format!("{hint}{}", pascal_case(&name))
                        } else {
                            format!("{hint}{}{}", pascal_case(&name), i + 1)
                        };
                        let (na, had) = rewrite_type(
                            a,
                            module,
                            &sub_hint,
                            scope_type_params,
                            used,
                            synthesized,
                            alloc,
                        );
                        had_any |= had;
                        na
                    })
                    .collect();
                (
                    InterfaceType::Struct {
                        module: sm,
                        name,
                        args: new_args,
                    },
                    had_any,
                )
            }
            InterfaceType::Enum {
                module: em,
                name,
                args,
            } => {
                let mut had_any = false;
                let new_args = args
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let sub_hint = if i == 0 {
                            format!("{hint}{}", pascal_case(&name))
                        } else {
                            format!("{hint}{}{}", pascal_case(&name), i + 1)
                        };
                        let (na, had) = rewrite_type(
                            a,
                            module,
                            &sub_hint,
                            scope_type_params,
                            used,
                            synthesized,
                            alloc,
                        );
                        had_any |= had;
                        na
                    })
                    .collect();
                (
                    InterfaceType::Enum {
                        module: em,
                        name,
                        args: new_args,
                    },
                    had_any,
                )
            }
            other => (other, false),
        }
    }

    for s in &mut schema.structs {
        let mut had_rel = false;
        let smod = s.module.clone();
        let sp = pascal_case(&s.name);
        for f in &mut s.fields {
            let hint = format!("{sp}{}", pascal_case(&f.name));
            let old = std::mem::replace(&mut f.ty, InterfaceType::Unit);
            let (nt, had) = rewrite_type(
                old,
                &smod,
                &hint,
                &s.type_params,
                &mut used,
                &mut synthesized,
                &alloc_struct,
            );
            f.ty = nt;
            had_rel |= had;
        }
        if had_rel {
            s.output_only = true;
        }
    }
    for e in &mut schema.enums {
        let mut had_rel = false;
        let emod = e.module.clone();
        let ep = pascal_case(&e.name);
        for v in &mut e.variants {
            let vp = pascal_case(&v.name);
            match &mut v.kind {
                InterfaceVariantKind::Unit => {}
                InterfaceVariantKind::Tuple { fields } => {
                    let multi = fields.len() > 1;
                    for (i, f) in fields.iter_mut().enumerate() {
                        let hint = if multi {
                            format!("{ep}{vp}{}", i + 1)
                        } else {
                            format!("{ep}{vp}")
                        };
                        let old = std::mem::replace(f, InterfaceType::Unit);
                        let (nt, had) = rewrite_type(
                            old,
                            &emod,
                            &hint,
                            &e.type_params,
                            &mut used,
                            &mut synthesized,
                            &alloc_struct,
                        );
                        *f = nt;
                        had_rel |= had;
                    }
                }
                InterfaceVariantKind::Struct { fields } => {
                    for f in fields {
                        let hint = format!("{ep}{vp}{}", pascal_case(&f.name));
                        let old = std::mem::replace(&mut f.ty, InterfaceType::Unit);
                        let (nt, had) = rewrite_type(
                            old,
                            &emod,
                            &hint,
                            &e.type_params,
                            &mut used,
                            &mut synthesized,
                            &alloc_struct,
                        );
                        f.ty = nt;
                        had_rel |= had;
                    }
                }
            }
        }
        if had_rel {
            e.output_only = true;
        }
    }
    for q in &mut schema.queries {
        if let Some(rt) = q.return_type.take() {
            let hint = pascal_case(&q.name);
            let (nt, _) = rewrite_type(
                rt,
                &q.module,
                &hint,
                &[],
                &mut used,
                &mut synthesized,
                &alloc_struct,
            );
            q.return_type = Some(nt);
        }
    }

    // Place synthesized row structs before user structs that reference them (and keep stable order).
    synthesized.extend(schema.structs);
    schema.structs = synthesized;

    // Transitive closure: mark any struct/enum that references an `output_only` struct/enum.
    let mut output_only_types: HashSet<(Vec<String>, String)> = HashSet::new();
    for s in &schema.structs {
        if s.output_only {
            output_only_types.insert((s.module.clone(), s.name.clone()));
        }
    }
    for e in &schema.enums {
        if e.output_only {
            output_only_types.insert((e.module.clone(), e.name.clone()));
        }
    }
    fn refs_output_only(ty: &InterfaceType, set: &HashSet<(Vec<String>, String)>) -> bool {
        match ty {
            InterfaceType::Struct { module, name, args }
            | InterfaceType::Enum { module, name, args } => {
                set.contains(&(module.clone(), name.clone()))
                    || args.iter().any(|a| refs_output_only(a, set))
            }
            InterfaceType::Maybe { inner } | InterfaceType::List { inner } => {
                refs_output_only(inner, set)
            }
            InterfaceType::Tuple { items } => items.iter().any(|i| refs_output_only(i, set)),
            InterfaceType::Record { .. } | InterfaceType::Rel { .. } => true,
            InterfaceType::Scalar { .. } | InterfaceType::Unit | InterfaceType::TypeParam { .. } => {
                false
            }
        }
    }
    loop {
        let mut changed = false;
        for s in &mut schema.structs {
            if !s.output_only && s.fields.iter().any(|f| refs_output_only(&f.ty, &output_only_types)) {
                s.output_only = true;
                output_only_types.insert((s.module.clone(), s.name.clone()));
                changed = true;
            }
        }
        for e in &mut schema.enums {
            if !e.output_only {
                let any = e.variants.iter().any(|v| match &v.kind {
                    InterfaceVariantKind::Unit => false,
                    InterfaceVariantKind::Tuple { fields } => {
                        fields.iter().any(|f| refs_output_only(f, &output_only_types))
                    }
                    InterfaceVariantKind::Struct { fields } => {
                        fields.iter().any(|f| refs_output_only(&f.ty, &output_only_types))
                    }
                });
                if any {
                    e.output_only = true;
                    output_only_types.insert((e.module.clone(), e.name.clone()));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    schema
}

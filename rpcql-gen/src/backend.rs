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
    }
    for m in &schema.modifications {
        for p in &m.params {
            visit_type_modules(&p.ty, current, &mut out);
        }
        if let InterfaceModReturn::Rows { fields } = &m.returns {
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

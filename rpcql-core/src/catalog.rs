use crate::dialect::Dialect;
use crate::span::Span;
use crate::types::{RecordType, Type};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Current serialization format version for all rpcql artifacts.
/// Version 0 is pre-release and may break without backwards compatibility.
pub const FORMAT_VERSION: u32 = 0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: BTreeMap<String, Type>,
    /// Column names with a database-side `DEFAULT` (or `SERIAL` / `IDENTITY`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub defaults: BTreeSet<String>,
    /// Column names declared `GENERATED ALWAYS` (read-only; cannot be assigned in `insert`/`update`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub generated: BTreeSet<String>,
    /// Optional dialect-specific SQL type names for columns mapped to opaque/text scalars
    /// (e.g. PostgreSQL `ENUM` type names needed when casting values in `INSERT`/`UPDATE`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_types: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl TableSchema {
    pub fn new(name: impl Into<String>, columns: BTreeMap<String, Type>) -> Self {
        Self {
            name: name.into(),
            columns,
            defaults: BTreeSet::new(),
            generated: BTreeSet::new(),
            custom_types: BTreeMap::new(),
            doc: None,
        }
    }

    pub fn has_default(&self, col: &str) -> bool {
        self.defaults.contains(col)
    }

    pub fn is_generated(&self, col: &str) -> bool {
        self.generated.contains(col)
    }

    /// True when `col` must be supplied in `insert` (non-nullable, no default, and not generated).
    pub fn is_required_on_insert(&self, col: &str) -> bool {
        let Some(ty) = self.columns.get(col) else {
            return false;
        };
        !ty.is_maybe() && !self.has_default(col) && !self.is_generated(col)
    }

    pub fn record_type(&self) -> RecordType {
        RecordType::new(self.columns.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub format_version: u32,
    pub tables: BTreeMap<String, TableSchema>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Catalog {
    pub fn new() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            tables: BTreeMap::new(),
        }
    }

    pub fn add_table(&mut self, table: TableSchema) {
        self.tables.insert(table.name.clone(), table);
    }

    pub fn get(&self, name: &str) -> Option<&TableSchema> {
        self.tables.get(name)
    }

    /// Checks that every table and column declared in `self` is compatibly satisfied by `actual`.
    /// Tables present only in `actual` and extra columns on existing tables are ignored, and
    /// narrowing `Maybe<T>` to `T` (e.g. `ALTER COLUMN ... SET NOT NULL`) is allowed.
    /// Missing tables/columns, incompatible base types, and widening `T` to `Maybe<T>` are
    /// reported as mismatches.
    pub fn diff(&self, actual: &Catalog) -> Vec<SchemaMismatch> {
        let mut mismatches = Vec::new();
        for (table_name, expected_table) in &self.tables {
            let Some(actual_table) = actual.tables.get(table_name) else {
                mismatches.push(SchemaMismatch::MissingTable {
                    table: table_name.clone(),
                });
                continue;
            };
            for (col_name, expected_ty) in &expected_table.columns {
                match actual_table.columns.get(col_name) {
                    None => mismatches.push(SchemaMismatch::MissingColumn {
                        table: table_name.clone(),
                        column: col_name.clone(),
                        expected: expected_ty.clone(),
                    }),
                    Some(actual_ty) if !is_type_compatible(expected_ty, actual_ty) => {
                        mismatches.push(SchemaMismatch::ColumnTypeMismatch {
                            table: table_name.clone(),
                            column: col_name.clone(),
                            expected: expected_ty.clone(),
                            actual: actual_ty.clone(),
                        });
                    }
                    Some(_) => {}
                }
            }
        }
        mismatches
    }

    /// Verifies that `actual` is compatibly satisfied by `self`, returning all mismatches on failure.
    pub fn verify_against(&self, actual: &Catalog) -> Result<(), SchemaMismatchError> {
        let mismatches = self.diff(actual);
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(SchemaMismatchError {
                mismatches,
                note: None,
            })
        }
    }
}

fn is_type_compatible(expected: &Type, actual: &Type) -> bool {
    expected == actual
        || matches!(expected, Type::Maybe(inner) if inner.as_ref() == actual)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaMismatch {
    MissingTable {
        table: String,
    },
    MissingColumn {
        table: String,
        column: String,
        expected: Type,
    },
    ColumnTypeMismatch {
        table: String,
        column: String,
        expected: Type,
        actual: Type,
    },
}

impl fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTable { table } => write!(f, "missing table `{table}`"),
            Self::MissingColumn {
                table,
                column,
                expected,
            } => write!(f, "missing column `{table}.{column}` (expected `{expected}`)"),
            Self::ColumnTypeMismatch {
                table,
                column,
                expected,
                actual,
            } => write!(
                f,
                "column `{table}.{column}` type mismatch: compiled as `{expected}`, database has `{actual}`"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaMismatchError {
    pub mismatches: Vec<SchemaMismatch>,
    pub note: Option<String>,
}

impl fmt::Display for SchemaMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "database schema does not match compiled module ({} mismatch{}):",
            self.mismatches.len(),
            if self.mismatches.len() == 1 { "" } else { "es" }
        )?;
        for m in &self.mismatches {
            write!(f, "\n  - {m}")?;
        }
        if let Some(note) = &self.note {
            write!(f, "\n  note: {note}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SchemaMismatchError {}


/// Parses a canonical `schema.json` string and checks its `format_version`.
pub fn load_catalog_from_json(raw: &str) -> Result<Catalog, String> {
    let catalog = serde_json::from_str::<Catalog>(raw)
        .map_err(|e| format!("failed to parse schema JSON: {e}"))?;
    if catalog.format_version != FORMAT_VERSION {
        return Err(format!(
            "schema JSON has format_version {}, expected {FORMAT_VERSION}",
            catalog.format_version
        ));
    }
    Ok(catalog)
}

/// Reads and parses a canonical `schema.json` file, verifying `format_version`.
pub fn load_catalog_from_json_file(path: &Path) -> Result<Catalog, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
    load_catalog_from_json(&raw).map_err(|e| format!("schema JSON `{}`: {e}", path.display()))
}

/// Reads and concatenates one or more SQL DDL files and loads them with `dialect`.
pub fn load_catalog_from_ddl_files(
    paths: &[PathBuf],
    dialect: &dyn Dialect,
) -> Result<Catalog, String> {
    let mut combined = String::new();
    for path in paths {
        let chunk = fs::read_to_string(path)
            .map_err(|e| format!("failed to read DDL `{}`: {e}", path.display()))?;
        combined.push_str(&chunk);
        combined.push('\n');
    }
    dialect
        .load_schema_ddl(&combined)
        .map_err(|e| format!("failed to load DDL: {e}"))
}

/// Lightweight, dialect-agnostic scanner that locates the byte [`Span`] of a `CREATE TABLE`
/// declaration (or a column inside it) in raw SQL DDL text for editor go-to-definition.
pub fn find_ddl_symbol_span(ddl: &str, table: &str, column: Option<&str>) -> Option<Span> {
    let tokens = tokenize_ddl(ddl);
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].eq_kw("alter") {
            idx += 1;
            if idx >= tokens.len() || !tokens[idx].eq_kw("table") {
                continue;
            }
            idx += 1;
            if idx + 1 < tokens.len()
                && tokens[idx].eq_kw("if")
                && tokens[idx + 1].eq_kw("exists")
            {
                idx += 2;
            }
            if idx < tokens.len() && tokens[idx].eq_kw("only") {
                idx += 1;
            }
            if idx >= tokens.len() || !tokens[idx].is_ident {
                continue;
            }
            let mut table_tok = &tokens[idx];
            idx += 1;
            if idx + 1 < tokens.len() && tokens[idx].text == "." && tokens[idx + 1].is_ident {
                table_tok = &tokens[idx + 1];
                idx += 2;
            }
            let matches_table = table_tok.unquoted().eq_ignore_ascii_case(table);
            let mut depth = 0usize;
            let mut at_action_start = true;
            while idx < tokens.len() {
                if depth == 0 && tokens[idx].text == ";" {
                    idx += 1;
                    break;
                }
                if tokens[idx].text == "(" {
                    depth += 1;
                    at_action_start = false;
                    idx += 1;
                    continue;
                }
                if tokens[idx].text == ")" {
                    depth = depth.saturating_sub(1);
                    at_action_start = false;
                    idx += 1;
                    continue;
                }
                if depth == 0 && tokens[idx].text == "," {
                    at_action_start = true;
                    idx += 1;
                    continue;
                }
                if depth == 0 && at_action_start && tokens[idx].eq_kw("add") {
                    at_action_start = false;
                    idx += 1;
                    if idx < tokens.len() && tokens[idx].eq_kw("column") {
                        idx += 1;
                    }
                    if idx + 2 < tokens.len()
                        && tokens[idx].eq_kw("if")
                        && tokens[idx + 1].eq_kw("not")
                        && tokens[idx + 2].eq_kw("exists")
                    {
                        idx += 3;
                    }
                    if let Some(target_col) = column
                        && matches_table
                        && idx < tokens.len()
                        && tokens[idx].is_ident
                        && !is_ddl_constraint_kw(&tokens[idx])
                        && tokens[idx].unquoted().eq_ignore_ascii_case(target_col)
                    {
                        return Some(tokens[idx].span);
                    }
                    continue;
                }
                at_action_start = false;
                idx += 1;
            }
            continue;
        }
        if !tokens[idx].eq_kw("create") {
            idx += 1;
            continue;
        }
        idx += 1;
        if idx < tokens.len() && (tokens[idx].eq_kw("temp") || tokens[idx].eq_kw("temporary")) {
            idx += 1;
        }
        if idx >= tokens.len() || !tokens[idx].eq_kw("table") {
            continue;
        }
        idx += 1;
        if idx + 2 < tokens.len()
            && tokens[idx].eq_kw("if")
            && tokens[idx + 1].eq_kw("not")
            && tokens[idx + 2].eq_kw("exists")
        {
            idx += 3;
        }
        if idx >= tokens.len() || !tokens[idx].is_ident {
            continue;
        }
        let mut table_tok = &tokens[idx];
        idx += 1;
        // Skip optional `schema.` qualifier.
        if idx + 1 < tokens.len() && tokens[idx].text == "." && tokens[idx + 1].is_ident {
            table_tok = &tokens[idx + 1];
            idx += 2;
        }
        if !table_tok.unquoted().eq_ignore_ascii_case(table) {
            continue;
        }
        let Some(target_col) = column else {
            return Some(table_tok.span);
        };
        if idx >= tokens.len() || tokens[idx].text != "(" {
            continue;
        }
        idx += 1;
        let mut depth = 1usize;
        let mut at_item_start = true;
        while idx < tokens.len() && depth > 0 {
            let tok = &tokens[idx];
            if tok.text == "(" {
                depth += 1;
                at_item_start = false;
            } else if tok.text == ")" {
                depth -= 1;
                at_item_start = false;
            } else if depth == 1 && tok.text == "," {
                at_item_start = true;
            } else if depth == 1 && at_item_start {
                at_item_start = false;
                if tok.is_ident
                    && !is_ddl_constraint_kw(tok)
                    && tok.unquoted().eq_ignore_ascii_case(target_col)
                {
                    return Some(tok.span);
                }
            }
            idx += 1;
        }
    }
    None
}

struct DdlTok<'a> {
    text: &'a str,
    span: Span,
    is_ident: bool,
    quoted: bool,
}

impl<'a> DdlTok<'a> {
    fn eq_kw(&self, kw: &str) -> bool {
        self.is_ident && !self.quoted && self.text.eq_ignore_ascii_case(kw)
    }

    fn unquoted(&self) -> Cow<'a, str> {
        if self.quoted && self.text.len() >= 2 {
            let quote = self.text.as_bytes()[0] as char;
            let inner = &self.text[1..self.text.len() - 1];
            let doubled = if quote == '"' { "\"\"" } else { "``" };
            if inner.contains(doubled) {
                Cow::Owned(inner.replace(doubled, &quote.to_string()))
            } else {
                Cow::Borrowed(inner)
            }
        } else {
            Cow::Borrowed(self.text)
        }
    }
}

fn is_ddl_constraint_kw(tok: &DdlTok<'_>) -> bool {
    if tok.quoted {
        return false;
    }
    matches!(
        tok.text.to_ascii_lowercase().as_str(),
        "primary" | "foreign" | "unique" | "check" | "constraint" | "index" | "key" | "fulltext"
            | "spatial"
    )
}

fn tokenize_ddl(ddl: &str) -> Vec<DdlTok<'_>> {
    let bytes = ddl.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b == b'"' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == quote {
                    i += 1;
                    if i < bytes.len() && bytes[i] == quote {
                        i += 1;
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if closed {
                out.push(DdlTok {
                    text: &ddl[start..i],
                    span: Span::new(start, i),
                    is_ident: true,
                    quoted: true,
                });
            }
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(DdlTok {
                text: &ddl[start..i],
                span: Span::new(start, i),
                is_ident: true,
                quoted: false,
            });
            continue;
        }
        if matches!(b, b'(' | b')' | b',' | b'.' | b';') {
            out.push(DdlTok {
                text: &ddl[i..i + 1],
                span: Span::new(i, i + 1),
                is_ident: false,
                quoted: false,
            });
        }
        i += 1;
    }
    out
}

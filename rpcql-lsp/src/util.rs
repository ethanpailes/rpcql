use lsp_types::{Position, Range, Uri};
use rpcql_compiler::token::TokenKind;
use rpcql_core::{LineIndex, Span};
use std::path::{Path, PathBuf};

pub fn span_to_range(index: &LineIndex, source: &str, span: Span) -> Range {
    let (sl, sc) = index.line_col_utf16(source, span.start);
    let (el, ec) = index.line_col_utf16(source, span.end);
    Range::new(Position::new(sl, sc), Position::new(el, ec))
}

pub fn pos_to_offset(index: &LineIndex, source: &str, pos: Position) -> usize {
    index.offset_from_utf16(source, pos.line, pos.character)
}

pub fn ranges_overlap(a: Range, b: Range) -> bool {
    a.start <= b.end && b.start <= a.end
}

pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let raw = uri.as_str().strip_prefix("file://")?;
    let path_str = raw.strip_prefix("localhost").unwrap_or(raw);
    if !path_str.starts_with('/') {
        return None;
    }
    Some(PathBuf::from(percent_decode(path_str)))
}

pub fn path_to_uri(path: &Path) -> Option<Uri> {
    let text = path.to_str()?;
    let mut encoded = String::with_capacity(text.len() + 7);
    encoded.push_str("file://");
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(hex_upper(byte >> 4));
            encoded.push(hex_upper(byte & 0x0f));
        }
    }
    encoded.parse::<Uri>().ok()
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ASKHUMAN: Should `rename` auto-escape bare reserved keywords (e.g. `type` -> `r#type`) or keep
// requiring an explicit `r#type` prefix (matching existing LSP tests and rust-analyzer)?
pub fn is_valid_ident(name: &str) -> bool {
    let (body, is_raw) = match name.strip_prefix("r#") {
        Some(rest) => (rest, true),
        None => (name, false),
    };
    if is_raw && body == "_" {
        return false;
    }
    let mut chars = body.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    is_raw || TokenKind::keyword(body).is_none()
}

pub const KEYWORDS: &[&str] = &[
    "break", "continue", "else", "enum", "false", "fn", "for", "if", "import", "in", "let",
    "match", "mod", "modify", "query", "rel", "return", "rowof", "schema", "struct", "suite",
    "true", "type", "typeof", "unknown", "var", "while", "Maybe", "List", "First", "One",
];

pub const REL_OPS: &[(&str, &str, &str)] = &[
    ("filter", "filter(pred: \\row -> bool) -> rel R", "Keep rows matching `pred`."),
    ("map", "map(proj: \\row -> S) -> rel S", "Project each row to a new record `S`."),
    (
        "inner_join",
        "inner_join(rhs: rel S, pred: \\(l, r) -> bool, [proj: \\(l, r) -> T]) -> rel T",
        "Inner join with `rhs`. `proj` may be omitted when joining on a same-named field.",
    ),
    (
        "left_join",
        "left_join(rhs: rel S, pred: \\(l, r) -> bool, [proj: \\(l, r) -> T]) -> rel T",
        "Left outer join with `rhs` (unmatched right fields become `Maybe`).",
    ),
    (
        "right_join",
        "right_join(rhs: rel S, pred: \\(l, r) -> bool, [proj: \\(l, r) -> T]) -> rel T",
        "Right outer join with `rhs` (unmatched left fields become `Maybe`).",
    ),
    (
        "outer_join",
        "outer_join(rhs: rel S, pred: \\(l, r) -> bool, [proj: \\(l, r) -> T]) -> rel T",
        "Full outer join with `rhs`.",
    ),
    (
        "cross_join",
        "cross_join(rhs: rel S, [proj: \\(l, r) -> T]) -> rel T",
        "Cartesian product with `rhs`. `proj` may be omitted when field names are disjoint.",
    ),
    (
        "filter_join",
        "filter_join(rhs: rel S, pred: \\(l, r) -> bool) -> rel R",
        "Keep rows of the left relation that match at least one row in `rhs` (semi-join / `EXISTS`). Never duplicates rows or emits columns from `rhs`. Allowed before `.update(...)` and `.delete()`.",
    ),
    (
        "exclude_join",
        "exclude_join(rhs: rel S, pred: \\(l, r) -> bool) -> rel R",
        "Keep rows of the left relation that match no row in `rhs` (anti-join / `NOT EXISTS`; `unknown` counts as no match). Never emits columns from `rhs`. Allowed before `.update(...)` and `.delete()`.",
    ),
    (
        "group_by",
        "group_by(:key1, ..., proj: \\row -> S) -> rel S",
        "Group rows by field specifiers and project using aggregates.",
    ),
    (
        "aggregate",
        "aggregate(proj: \\row -> S) -> rel S",
        "Aggregate the entire relation into a single row.",
    ),
    (
        "window",
        "window([partition(:k, ...)], [sort(:s, ...)], [rows(frame) | range(frame)], proj: \\row -> S) -> rel S",
        "Evaluate window functions over each row without collapsing rows. Frame uses `@`-relative `..=` bounds (e.g. `..=@`, `..=@-1`, `@-2..=@+2`).",
    ),
    (
        "sort",
        "sort(:field [asc|desc] [unknowns_first|unknowns_last], ...) -> rel R",
        "Order rows by one or more sort keys.",
    ),
    ("limit", "limit(n: int) -> rel R", "Return at most `n` rows."),
    ("first", "first() -> First<R>", "Return at most 1 row (lowered with `LIMIT 1`)."),
    ("one", "one() -> One<R>", "Return exactly 1 row (lowered with `LIMIT 2`; errors if 0 or >1 rows match)."),
    ("offset", "offset(n: int) -> rel R", "Skip the first `n` rows."),
    (
        "lock_for_update",
        "lock_for_update([nowait | skip_locked]) -> T",
        "Acquire an exclusive row lock (`FOR UPDATE`) on the returned rows. Must be the final operation inside a `query`.",
    ),
    (
        "lock_for_share",
        "lock_for_share([nowait | skip_locked]) -> T",
        "Acquire a shared row lock (`FOR SHARE`, or `LOCK IN SHARE MODE` on MariaDB) on the returned rows. Must be the final operation inside a `query`.",
    ),
    ("distinct", "distinct() -> rel R", "Deduplicate identical rows."),
    ("union", "union(rhs: rel R) -> rel R", "Set union (deduplicated) with `rhs`."),
    ("union_all", "union_all(rhs: rel R) -> rel R", "Multiset union (keeping duplicates) with `rhs`."),
    ("intersect", "intersect(rhs: rel R) -> rel R", "Set intersection with `rhs`."),
    ("except", "except(rhs: rel R) -> rel R", "Set difference (`self` minus `rhs`)."),
    (
        "insert",
        "insert(values: { ... } | source: rel R | rows: List<Struct>) -> mod int",
        "Insert a row literal, relation, or list of structs into the target base table.",
    ),
    (
        "update",
        "update(updater: \\row -> row { ... }) -> mod int",
        "Update matching rows of the target base table.",
    ),
    (
        "update_from_join",
        "update_from_join(source: rel S, pred: \\(t, s) -> bool, updater: \\(t, s) -> t { ... }) -> mod int",
        "Update rows of the target base table using values joined from `source` (`UPDATE ... FROM` on PostgreSQL/SQLite, `UPDATE ... INNER JOIN ... SET` on MySQL/MariaDB).",
    ),
    (
        "delete",
        "delete() -> mod int",
        "Delete matching rows of the target base table (requires at least one `.filter(...)`).",
    ),
];

pub const MOD_OPS: &[(&str, &str, &str)] = &[
    (
        "on_conflict",
        "on_conflict(:col1, ..., [updater: \\(existing, excluded) -> existing { ... }]) -> mod int",
        "Handle unique/primary-key conflicts on `insert` (DO NOTHING when `updater` is omitted, DO UPDATE otherwise).",
    ),
    (
        "returning",
        "returning(proj: \\row -> S) -> mod rel S",
        "Project inserted, upserted, updated, or deleted rows (supported by PostgreSQL and SQLite).",
    ),
];

pub const MOD_REL_OPS: &[(&str, &str, &str)] = &[
    (
        "first",
        "first() -> mod First<S>",
        "Return at most 1 row from a `.returning(...)` modification (enforced on returned rows; does not cap or truncate the mutation).",
    ),
    (
        "one",
        "one() -> mod One<S>",
        "Return exactly 1 row from a `.returning(...)` modification (enforced on returned rows; errors if 0 or >1 rows are returned).",
    ),
];

pub const BUILTINS: &[(&str, &str, &str)] = &[
    ("cast", "cast(value: S, target_type: T) -> T", "Explicitly convert a scalar value (or `Maybe<S>`) to another dialect scalar type (e.g. `cast(\"...\", uuid)`)."),
    ("is_unknown", "is_unknown(value: Maybe<T>) -> bool", "Returns `true` when `value` is `unknown`."),
    ("is_empty", "is_empty(list: List<T>) -> bool", "Returns `true` when `list` has length 0."),
    ("len", "len(list: List<T>) -> int", "Returns the number of elements in `list`."),
    ("append", "append(list: List<T>, elem: T) -> List<T>", "Returns a new list with `elem` appended to `list`."),
    ("concat", "concat(left: List<T>, right: List<T>) -> List<T>", "Returns a new list formed by concatenating `left` and `right`."),
    ("count", "count([expr]) -> int", "Aggregate count of rows (or non-`unknown` values)."),
    ("sum", "sum(expr: T) -> Maybe<T>", "Aggregate sum of numeric values."),
    ("avg", "avg(expr: T) -> Maybe<U>", "Aggregate average of numeric values."),
    ("min", "min(expr: T) -> Maybe<T>", "Aggregate minimum value."),
    ("max", "max(expr: T) -> Maybe<T>", "Aggregate maximum value."),
    ("row_number", "row_number() -> int", "Window: 1-based sequential row index within the partition (requires `sort`)."),
    ("rank", "rank() -> int", "Window: 1-based rank with gaps for ties (requires `sort`)."),
    ("dense_rank", "dense_rank() -> int", "Window: 1-based rank without gaps for ties (requires `sort`)."),
    ("ntile", "ntile(n: int) -> int", "Window: divide partition into `n` roughly equal buckets `1..=n` (requires `sort`)."),
    ("percent_rank", "percent_rank() -> float", "Window: relative rank `(rank - 1) / (total_rows - 1)` in `[0, 1]` (requires `sort`)."),
    ("cume_dist", "cume_dist() -> float", "Window: cumulative distribution `peers_and_preceding / total_rows` in `(0, 1]` (requires `sort`)."),
    ("lag", "lag(expr: T, [offset: int, [default: T]]) -> T | Maybe<T>", "Window: value of `expr` `offset` rows earlier (default 1); returns `T` when both `expr` and `default` are non-`Maybe` (requires `sort`)."),
    ("lead", "lead(expr: T, [offset: int, [default: T]]) -> T | Maybe<T>", "Window: value of `expr` `offset` rows later (default 1); returns `T` when both `expr` and `default` are non-`Maybe` (requires `sort`)."),
    ("first_value", "first_value(expr: T) -> Maybe<T>", "Window: value of `expr` at the first row of the current frame (requires `sort`)."),
    ("last_value", "last_value(expr: T) -> Maybe<T>", "Window: value of `expr` at the last row of the current frame (requires `sort`)."),
    ("nth_value", "nth_value(expr: T, n: int) -> Maybe<T>", "Window: value of `expr` at the 1-based `n`-th row of the current frame (requires `sort`)."),
    ("assert", "assert(cond: bool, [msg: string]) -> ()", "Test: fail the test if `cond` is not `true`."),
    ("assert_eq", "assert_eq(actual: T, expected: T, [msg: string]) -> ()", "Test: fail the test if `actual != expected` (structural equality; `unknown == unknown`)."),
    ("assert_ne", "assert_ne(actual: T, expected: T, [msg: string]) -> ()", "Test: fail the test if `actual == expected`."),
    ("assert_bag_eq", "assert_bag_eq(actual: List<T>, expected: List<T>, [msg: string]) -> ()", "Test: fail the test if `actual` and `expected` differ as unordered multisets."),
    ("assert_err", "assert_err(expr: T) -> ()", "Test: fail the test unless evaluating `expr` raises a runtime or database error."),
];

pub fn rel_op_info(name: &str) -> Option<(&'static str, &'static str)> {
    REL_OPS
        .iter()
        .chain(MOD_OPS.iter())
        .find(|(n, _, _)| *n == name)
        .map(|(_, sig, doc)| (*sig, *doc))
}

pub fn mod_rel_op_info(name: &str) -> Option<(&'static str, &'static str)> {
    MOD_REL_OPS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, sig, doc)| (*sig, *doc))
}

pub fn builtin_info(name: &str) -> Option<(&'static str, &'static str)> {
    BUILTINS
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, sig, doc)| (*sig, *doc))
}

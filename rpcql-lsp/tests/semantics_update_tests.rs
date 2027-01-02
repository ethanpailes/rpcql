use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionResponse, DocumentHighlightKind, Documentation,
    GotoDefinitionResponse, Hover, HoverContents, InlayHint, InlayHintLabel, MarkupContent,
    Position, PrepareRenameResponse, Range, SemanticTokensResult, TextEdit, Uri,
};
use rpcql_core::LineIndex;
use rpcql_lsp::features;
use rpcql_lsp::state::{WorldState, diagnostics_for};
use rpcql_lsp::util::{is_valid_ident, path_to_uri};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const TT_KEYWORD: u32 = 0;
const TT_STRUCT: u32 = 2;
const TT_FUNCTION: u32 = 6;
const TT_VARIABLE: u32 = 8;
const TT_PROPERTY: u32 = 10;
const TT_NAMESPACE: u32 = 11;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_lsp_sem_update_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        path
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn project_with_dialect(name: &str, dialect: &str, schema: &str) -> TempProject {
    let proj = TempProject::new(name);
    proj.write(
        "rpcql.toml",
        &format!("dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n"),
    );
    proj.write("schema.sql", schema);
    proj
}

fn sqlite_project(name: &str, schema: &str) -> TempProject {
    project_with_dialect(name, "sqlite", schema)
}

fn open_single_doc(proj: &TempProject, rel: &str, src: &str) -> (WorldState, Uri) {
    let path = proj.write(rel, src);
    let uri = path_to_uri(&path).unwrap();
    let mut state = WorldState::new();
    let _ = state.open_doc(uri.clone(), 1, src.to_string());
    (state, uri)
}

#[track_caller]
fn assert_no_diagnostics(doc: &rpcql_lsp::state::Document) {
    let diags = diagnostics_for(doc);
    assert!(diags.is_empty(), "expected no diagnostics, got:\n{diags:#?}\nsource:\n{}", doc.text);
}

#[track_caller]
fn pos_of(src: &str, needle: &str, byte_offset: usize) -> Position {
    let byte = src
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in:\n{src}"))
        + byte_offset;
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

#[track_caller]
fn nth_pos_of(src: &str, needle: &str, occurrence: usize, byte_offset: usize) -> Position {
    let byte = src
        .match_indices(needle)
        .nth(occurrence)
        .unwrap_or_else(|| panic!("occurrence {occurrence} of `{needle}` not found in:\n{src}"))
        .0
        + byte_offset;
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

fn full_range() -> Range {
    Range::new(Position::new(0, 0), Position::new(10_000, 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecodedToken {
    line: u32,
    start: u32,
    length: u32,
    token_type: u32,
}

fn decode_semantic_tokens(res: SemanticTokensResult) -> Vec<DecodedToken> {
    let SemanticTokensResult::Tokens(tokens) = res else {
        panic!("expected full semantic tokens, got {res:?}");
    };
    let mut out = Vec::with_capacity(tokens.data.len());
    let mut line = 0u32;
    let mut start = 0u32;
    for tok in tokens.data {
        assert!(tok.length > 0, "semantic token must have positive length: {tok:?}");
        line += tok.delta_line;
        start = if tok.delta_line == 0 {
            start + tok.delta_start
        } else {
            tok.delta_start
        };
        out.push(DecodedToken {
            line,
            start,
            length: tok.length,
            token_type: tok.token_type,
        });
    }
    // Re-check monotonicity with true `start` values stored above.
    for pair in out.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        assert!(
            a.line < b.line || (a.line == b.line && a.start + a.length <= b.start),
            "tokens not strictly ordered/disjoint: {a:?} before {b:?}"
        );
    }
    out
}

fn token_at(tokens: &[DecodedToken], pos: Position) -> Option<DecodedToken> {
    tokens
        .iter()
        .copied()
        .find(|t| t.line == pos.line && t.start == pos.character)
}

fn hover_text(hover: Option<Hover>) -> Option<String> {
    hover.map(|h| match h.contents {
        HoverContents::Markup(MarkupContent { value, .. }) => value,
        other => panic!("expected markdown hover, got {other:?}"),
    })
}

fn completion_items(resp: Option<CompletionResponse>) -> Vec<CompletionItem> {
    match resp {
        None => Vec::new(),
        Some(CompletionResponse::Array(items)) => items,
        Some(CompletionResponse::List(list)) => list.items,
    }
}

fn completion_labels(resp: Option<CompletionResponse>) -> Vec<String> {
    completion_items(resp)
        .into_iter()
        .map(|i| i.label)
        .collect()
}

fn completion_doc(item: &CompletionItem) -> String {
    match &item.documentation {
        None => String::new(),
        Some(Documentation::String(s)) => s.clone(),
        Some(Documentation::MarkupContent(m)) => m.value.clone(),
    }
}

fn hint_labels(hints: Vec<InlayHint>) -> Vec<String> {
    hints
        .into_iter()
        .map(|h| match h.label {
            InlayHintLabel::String(s) => s,
            other => panic!("expected string inlay hint label, got {other:?}"),
        })
        .collect()
}

fn sig_label_and_doc(doc: &rpcql_lsp::state::Document, pos: Position) -> (String, String, Option<u32>) {
    let sh = features::signature_help(doc, pos).expect("expected signature help");
    let sig = sh.signatures.first().expect("expected at least one signature");
    let text = match &sig.documentation {
        None => String::new(),
        Some(Documentation::String(s)) => s.clone(),
        Some(Documentation::MarkupContent(m)) => m.value.clone(),
    };
    (sig.label.clone(), text, sh.active_parameter)
}

fn apply_edits(src: &str, edits: &[TextEdit]) -> String {
    let idx = LineIndex::new(src);
    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let s = idx.offset_from_utf16(src, e.range.start.line, e.range.start.character);
            let t = idx.offset_from_utf16(src, e.range.end.line, e.range.end.character);
            assert!(s <= t, "inverted edit range: {e:?}");
            (s, t, e.new_text.as_str())
        })
        .collect();
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = src.to_string();
    let mut prev_start = usize::MAX;
    for (s, t, replacement) in byte_edits {
        assert!(t <= prev_start, "overlapping edits: [{s}..{t}) vs prev_start={prev_start}");
        out.replace_range(s..t, replacement);
        prev_start = s;
    }
    out
}

fn rename_single_file(state: &WorldState, uri: &Uri, pos: Position, new_name: &str) -> String {
    let doc = state.get(uri).unwrap();
    let mut ws = features::rename(state, doc, pos, new_name)
        .expect("rename failed")
        .expect("expected workspace edit");
    let edits = ws
        .changes
        .as_mut()
        .and_then(|m| m.remove(uri))
        .expect("expected edits for file");
    apply_edits(&doc.text, &edits)
}

fn scalar_location(resp: Option<GotoDefinitionResponse>) -> lsp_types::Location {
    match resp.expect("expected goto-definition result") {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected scalar location, got {other:?}"),
    }
}

// Decision #2: Raw identifiers (`r#ident`)

#[test]
fn raw_ident_semantic_tokens_never_keyword_and_cover_full_span() {
    let proj = sqlite_project(
        "raw_sem",
        "CREATE TABLE \"type\" (id INTEGER PRIMARY KEY, \"type\" TEXT NOT NULL);\n",
    );
    let src = "\
import schema::r#type;

struct S {
    r#type: text,
}

query q_ops(val: text) {
    let r#type = val;
    let _s = S { r#type };
    schema::r#type
        .sort(:r#type asc)
        .map(\\e -> { r#type: e.r#type })
}

modify m_ins() {
    let r#type = \"x\";
    schema::r#type.insert({ r#type })
}

modify m_ins_lit() {
    let r#rowof = 1;
    let r#noop = 2;
    let _sum = r#rowof + r#noop;
    r#type.insert({ r#type: \"x\" })
}

suite raw_suite {
    db d {
        r#type { { r#type: \"x\" } }
    }
    test t() using d {
        let r#type = \"y\";
        seed r#type { { r#type } };
        let _rows = q_ops(r#type);
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    let idx = LineIndex::new(src);

    // Every `r#type` token in the file must never be tagged `KEYWORD` and must span all 6 chars.
    let mut seen = 0usize;
    for (byte, _) in src.match_indices("r#type") {
        seen += 1;
        let (line, col) = idx.line_col_utf16(src, byte);
        let pos = Position::new(line, col);
        let covering: Vec<_> = tokens
            .iter()
            .copied()
            .filter(|t| t.line == pos.line && t.start < pos.character + 6 && t.start + t.length > pos.character)
            .collect();
        for tok in &covering {
            assert_ne!(
                tok.token_type, TT_KEYWORD,
                "r#type occurrence #{seen} at {pos:?} was tagged KEYWORD: {tok:?}"
            );
            assert_eq!(
                (tok.start, tok.length),
                (pos.character, 6),
                "r#type occurrence #{seen} at {pos:?} should cover full 6-char span, got {tok:?}"
            );
        }
    }
    assert!(seen >= 15, "expected at least 15 `r#type` occurrences, saw {seen}");

    // Spot-check expected non-keyword classifications across key syntactic sites.
    assert_eq!(token_at(&tokens, pos_of(src, "import schema::r#type;", 15)).unwrap().token_type, TT_NAMESPACE);
    assert_eq!(token_at(&tokens, pos_of(src, "r#type: text,", 0)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "let r#type = val;", 4)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "schema::r#type\n", 8)).unwrap().token_type, TT_NAMESPACE);
    assert_eq!(token_at(&tokens, pos_of(src, ":r#type asc", 1)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "{ r#type: e.r#type }", 2)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "{ r#type: e.r#type }", 12)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "insert({ r#type })", 9)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "insert({ r#type: \"x\" })", 9)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "{ { r#type: \"x\" } }", 4)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "seed r#type { { r#type } }", 16)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "let r#rowof = 1;", 4)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "let r#rowof = 1;", 4)).unwrap().length, 7);
    assert_eq!(token_at(&tokens, pos_of(src, "let r#noop = 2;", 4)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "let r#noop = 2;", 4)).unwrap().length, 6);
}

#[test]
fn raw_ident_hover_goto_references_and_highlight_across_entire_token() {
    let ddl = "CREATE TABLE \"type\" (\n    id INTEGER PRIMARY KEY,\n    \"type\" TEXT NOT NULL\n);\n";
    let proj = sqlite_project("raw_nav", ddl);
    let schema_uri = path_to_uri(&proj.path("schema.sql")).unwrap();
    let src = "\
import schema::r#type;

fn echo(r#type: text) -> text {
    let copy = r#type;
    copy
}

query read_type() {
    r#type.map(\\e -> { r#type: e.r#type })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let def_start = pos_of(src, "fn echo(r#type:", 8);
    let def_range = Range::new(def_start, Position::new(def_start.line, def_start.character + 6));
    let use_start = pos_of(src, "let copy = r#type;", 11);
    let use_range = Range::new(use_start, Position::new(use_start.line, use_start.character + 6));

    // Cursor on `r` (0), `#` (1), `t` (2), `y` (3), and `e` (5) of `r#type`.
    for offset in [0usize, 1, 2, 3, 5] {
        let pos = pos_of(src, "let copy = r#type;", 11 + offset);
        let h = hover_text(features::hover(doc, pos)).unwrap_or_else(|| panic!("no hover at offset {offset}"));
        assert!(h.contains("type: text"), "unexpected hover at offset {offset}: {h}");

        let loc = scalar_location(features::goto_definition(doc, pos));
        assert_eq!(loc.uri, uri);
        assert_eq!(loc.range, def_range, "goto-def mismatch at offset {offset}");

        let refs = features::references(&state, doc, pos, true).unwrap();
        let ref_ranges: Vec<Range> = refs.into_iter().map(|l| l.range).collect();
        assert_eq!(ref_ranges, vec![def_range, use_range], "refs mismatch at offset {offset}");

        let refs_no_decl = features::references(&state, doc, pos, false).unwrap();
        let ref_ranges_no_decl: Vec<Range> = refs_no_decl.into_iter().map(|l| l.range).collect();
        assert_eq!(ref_ranges_no_decl, vec![use_range], "refs(no decl) mismatch at offset {offset}");

        let hl = features::document_highlight(doc, pos).unwrap();
        assert_eq!(hl.len(), 2, "highlight count mismatch at offset {offset}: {hl:?}");
        assert_eq!(hl[0].range, def_range);
        assert_eq!(hl[0].kind, Some(DocumentHighlightKind::WRITE));
        assert_eq!(hl[1].range, use_range);
        assert_eq!(hl[1].kind, Some(DocumentHighlightKind::READ));
    }

    // Raw table and column `goto_definition` also resolve across `r`, `#`, and `type`.
    for offset in [0usize, 1, 2] {
        let tbl_loc = scalar_location(features::goto_definition(doc, pos_of(src, "r#type.map", offset)));
        assert_eq!(tbl_loc.uri, schema_uri);
        assert_eq!(tbl_loc.range.start.line, 0);

        let col_loc = scalar_location(features::goto_definition(doc, pos_of(src, "e.r#type", 2 + offset)));
        assert_eq!(col_loc.uri, schema_uri);
        assert_eq!(col_loc.range.start.line, 2);
    }
}

#[test]
fn raw_ident_prepare_rename_rename_and_shorthand_expansion() {
    let proj = sqlite_project(
        "raw_rename",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, \"type\" INTEGER NOT NULL, kind INTEGER NOT NULL);\n",
    );

    // Rename `r#type` -> `kind` (local + struct shorthand + record shorthand).
    let src_from_raw = "\
struct Boxed { r#type: int }
fn f() {
    let r#type = 1;
    let _b = Boxed { r#type };
    let _m = schema::items.insert({ r#type, kind: 2 });
    let _q = schema::items.map(\\r -> { r#type });
    r#type
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/from_raw.rpcql", src_from_raw);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let def_start = pos_of(src_from_raw, "let r#type = 1;", 4);
    for offset in [0usize, 1, 2, 5] {
        let prep = features::prepare_rename(doc, pos_of(src_from_raw, "let r#type = 1;", 4 + offset))
            .unwrap_or_else(|| panic!("prepare_rename returned None at offset {offset}"));
        let PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } = prep else {
            panic!("expected RangeWithPlaceholder, got {prep:?}");
        };
        assert_eq!(
            range,
            Range::new(def_start, Position::new(def_start.line, def_start.character + 6))
        );
        assert_eq!(placeholder, "r#type");
    }

    let renamed = rename_single_file(&state, &uri, pos_of(src_from_raw, "let r#type = 1;", 5), "kind");
    let expected = "\
struct Boxed { r#type: int }
fn f() {
    let kind = 1;
    let _b = Boxed { r#type: kind };
    let _m = schema::items.insert({ r#type: kind, kind: 2 });
    let _q = schema::items.map(\\r -> { r#type: kind });
    kind
}
";
    assert_eq!(renamed, expected);
    assert!(!renamed.contains("r#kind"), "must not leave stray r# prefix");

    // Rename `struct Boxed` raw field `r#type` -> `kind` expands `Boxed { r#type }` -> `Boxed { kind: r#type }`.
    let raw_field_renamed = rename_single_file(
        &state,
        &uri,
        pos_of(src_from_raw, "struct Boxed { r#type: int }", 15),
        "kind",
    );
    assert!(
        raw_field_renamed.contains("struct Boxed { kind: int }")
            && raw_field_renamed.contains("Boxed { kind: r#type }"),
        "unexpected raw struct field rename:\n{raw_field_renamed}"
    );

    // Rename `kind` -> `r#type` (local + struct shorthand + record shorthand, no double `r#r#`).
    let src_to_raw = "\
struct Tagged { kind: int }
fn f() {
    let kind = 1;
    let _t = Tagged { kind };
    let _m = schema::items.insert({ r#type: 2, kind });
    let _q = schema::items.map(\\r -> { kind });
    kind
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/to_raw.rpcql", src_to_raw);
    assert_no_diagnostics(state.get(&uri).unwrap());

    let renamed = rename_single_file(&state, &uri, pos_of(src_to_raw, "let kind = 1;", 4), "r#type");
    let expected = "\
struct Tagged { kind: int }
fn f() {
    let r#type = 1;
    let _t = Tagged { kind: r#type };
    let _m = schema::items.insert({ r#type: 2, kind: r#type });
    let _q = schema::items.map(\\r -> { kind: r#type });
    r#type
}
";
    assert_eq!(renamed, expected);
    assert!(!renamed.contains("r#r#"), "must not double-prefix r#");

    // Renaming to a raw non-keyword drops the unnecessary `r#` prefix.
    let non_kw_raw = rename_single_file(&state, &uri, pos_of(src_to_raw, "let kind = 1;", 4), "r#label");
    assert!(non_kw_raw.contains("let label = 1;") && !non_kw_raw.contains("r#label"), "{non_kw_raw}");

    // Struct field shorthand expansion with raw identifiers.
    let field_renamed = rename_single_file(
        &state,
        &uri,
        pos_of(src_to_raw, "struct Tagged { kind: int }", 16),
        "r#type",
    );
    assert!(
        field_renamed.contains("struct Tagged { r#type: int }")
            && field_renamed.contains("Tagged { r#type: kind }"),
        "unexpected struct field rename:\n{field_renamed}"
    );
}

#[test]
fn raw_ident_rename_rejections_and_validation() {
    let proj = sqlite_project("raw_reject", "");
    let src = "fn f() -> int { let kind = 1; kind }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let pos = pos_of(src, "let kind", 4);

    for kw in ["type", "fn", "mod", "in"] {
        assert!(!is_valid_ident(kw), "{kw} should be rejected");
        let err = features::rename(&state, doc, pos, kw).unwrap_err();
        assert!(
            err.contains(&format!("r#{kw}")),
            "expected hint mentioning `r#{kw}` for bare keyword `{kw}`, got: {err}"
        );
    }

    for invalid in ["r#", "r#_", "r#123", "r#r#type", "r# type", "", "123", "a-b"] {
        assert!(!is_valid_ident(invalid), "{invalid:?} should be rejected");
        let err = features::rename(&state, doc, pos, invalid).unwrap_err();
        assert!(
            err.contains("not a valid rpcql identifier") && !err.contains("raw identifier"),
            "unexpected error for `{invalid}`: {err}"
        );
    }

    for valid in ["r#type", "r#fn", "r#foo", "r#_x", "rowof", "noop", "kind"] {
        assert!(is_valid_ident(valid), "{valid:?} should be valid");
    }
}

#[test]
fn raw_ident_completion_and_path_resolution() {
    let proj = sqlite_project(
        "raw_comp",
        "CREATE TABLE \"type\" (id INTEGER PRIMARY KEY, \"type\" TEXT NOT NULL);\nCREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    proj.write("rpcql/m.rpcql", "enum r#type { Plain, r#match }\n");
    proj.write("rpcql/in.rpcql", "enum r#type { Nested }\n");

    // Table, column, `schema::r#ty`, local `r#type::`, and qualified `m::r#type::`.
    let src = "\
import m;
import r#in;
enum r#type { Alpha, r#in }
enum r#schema { OnlyVariant }
fn f() {
    let _s1 = schema::;
    let _s2 = schema::r#ty;
    let _rs = r#schema::;
    let _e1 = r#type::;
    let _e2 = m::r#type::;
    let _e3 = r#in::r#type::;
    let _q = schema::r#type.map(\\e -> { x: e. });
    let _bad_schema = schema::bar#ty;
    let _bad_local = bar#type::;
    let _bad_path = m::bar#type::;
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    // `schema::` sets `insert_text: Some("r#type")` for `type` and `None` for `users`.
    let schema_items = completion_items(features::completion(doc, pos_of(src, "schema::;", 8)));
    let type_tbl = schema_items.iter().find(|i| i.label == "type").expect("`type` table");
    assert_eq!(type_tbl.insert_text.as_deref(), Some("r#type"));
    let users_tbl = schema_items.iter().find(|i| i.label == "users").expect("`users` table");
    assert_eq!(users_tbl.insert_text, None);

    // `schema::r#ty` resolves `type` with `insert_text: Some("r#type")`.
    let raw_schema_items = completion_items(features::completion(doc, pos_of(src, "schema::r#ty;", 12)));
    let raw_type_tbl = raw_schema_items
        .iter()
        .find(|i| i.label == "type")
        .expect("`type` table after `schema::r#ty`");
    assert_eq!(raw_type_tbl.insert_text.as_deref(), Some("r#type"));

    // Column named `type` gets `insert_text: Some("r#type")`; `id` gets `None`.
    let col_items = completion_items(features::completion(doc, pos_of(src, "x: e. }", 5)));
    let type_col = col_items.iter().find(|i| i.label == "type").expect("`type` column");
    assert_eq!(type_col.insert_text.as_deref(), Some("r#type"));
    let id_col = col_items.iter().find(|i| i.label == "id").expect("`id` column");
    assert_eq!(id_col.insert_text, None);

    // `r#type::` resolves local enum variants (with raw `insert_text` for keyword variant).
    let local_enum = completion_items(features::completion(doc, pos_of(src, "r#type::;", 8)));
    let local_labels: Vec<&str> = local_enum.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(local_labels, vec!["Alpha", "in"]);
    assert_eq!(local_enum[0].insert_text, None);
    assert_eq!(local_enum[1].insert_text.as_deref(), Some("r#in"));

    // `r#schema::` resolves `enum r#schema`, not catalog tables.
    let raw_schema_enum = completion_labels(features::completion(doc, pos_of(src, "r#schema::;", 10)));
    assert_eq!(raw_schema_enum, vec!["OnlyVariant"]);

    // `m::r#type::` resolves imported module's enum variants.
    let mod_enum = completion_items(features::completion(doc, pos_of(src, "m::r#type::;", 11)));
    let mod_labels: Vec<&str> = mod_enum.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(mod_labels, vec!["Plain", "match"]);
    assert_eq!(mod_enum[1].insert_text.as_deref(), Some("r#match"));

    // `r#in::r#type::` resolves when the module segment itself is raw.
    let raw_mod_enum = completion_labels(features::completion(doc, pos_of(src, "r#in::r#type::;", 14)));
    assert_eq!(raw_mod_enum, vec!["Nested"]);

    // `bar#foo` must NOT be treated as a raw identifier.
    let bad_schema = completion_labels(features::completion(doc, pos_of(src, "schema::bar#ty;", 14)));
    assert!(
        !bad_schema.iter().any(|l| l == "users"),
        "`schema::bar#ty` should not trigger `schema::` completion: {bad_schema:?}"
    );
    let bad_local = completion_labels(features::completion(doc, pos_of(src, "bar#type::;", 10)));
    assert!(
        bad_local.is_empty(),
        "`bar#type::` should not resolve local `enum r#type`: {bad_local:?}"
    );
    let bad_path = completion_labels(features::completion(doc, pos_of(src, "m::bar#type::;", 13)));
    assert!(
        bad_path.is_empty(),
        "`m::bar#type::` should not resolve local or `m::r#type`: {bad_path:?}"
    );
}

#[test]
fn raw_ident_signature_help() {
    let proj = sqlite_project("raw_sig", "");
    proj.write(
        "rpcql/m.rpcql",
        "/// Qualified helper.\nfn r#type(a: int, b: text) -> int { a }\n/// Module-only helper.\nfn r#match(v: int) -> int { v }\n",
    );
    let src = "\
import m;

/// Raw fn doc.
fn r#fn(x: int, y: text) -> int { x }

/// Local raw type fn doc.
fn r#type(k: int) -> int { k }

fn caller() {
    let _a = r#fn(1, \"ok\");
    let _b = r#type(7);
    let _c = m::r#type(2, \"hi\");
    let _d = m::bar#match(2);
    let _e = m::bar#type(2);
    let _f = bar#type(2);
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    let (label, doc_text, active) = sig_label_and_doc(doc, pos_of(src, "r#fn(1, \"ok\")", 8));
    assert!(label.contains("x: int") && label.contains("y: text"), "{label}");
    assert!(doc_text.contains("Raw fn doc."), "{doc_text}");
    assert_eq!(active, Some(1));

    let (lt_label, lt_doc, lt_active) = sig_label_and_doc(doc, pos_of(src, "r#type(7)", 7));
    assert!(lt_label.contains("k: int"), "{lt_label}");
    assert!(lt_doc.contains("Local raw type fn doc."), "{lt_doc}");
    assert_eq!(lt_active, Some(0));

    let (q_label, q_doc, q_active) = sig_label_and_doc(doc, pos_of(src, "m::r#type(2,", 10));
    assert!(q_label.contains("a: int") && q_label.contains("b: text"), "{q_label}");
    assert!(q_doc.contains("Qualified helper."), "{q_doc}");
    assert_eq!(q_active, Some(0));

    // `bar#ident` is not treated as a raw identifier, so it must not resolve `m::` or local `fn r#type`.
    assert!(
        features::signature_help(doc, pos_of(src, "m::bar#match(2)", 13)).is_none(),
        "`m::bar#match(` should not resolve `m::r#match`"
    );
    assert!(
        features::signature_help(doc, pos_of(src, "m::bar#type(2)", 12)).is_none(),
        "`m::bar#type(` must not resolve `m::r#type` or local `fn r#type`"
    );
    assert!(
        features::signature_help(doc, pos_of(src, " bar#type(2)", 10)).is_none(),
        "`bar#type(` must not resolve local `fn r#type`"
    );
}

// Decision #5a: Single-row `returning` `.first()` / `.one()`

#[test]
fn mod_returning_first_one_dot_completion() {
    let sqlite = sqlite_project(
        "mod_ret_comp_sqlite",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let pg = project_with_dialect(
        "mod_ret_comp_pg",
        "postgres",
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT NOT NULL);\n",
    );

    // `mod rel S` offers `first` and `one` without mentioning SQL `LIMIT`.
    let mod_rel_src = "import schema::users;\nmodify m() {\n    users.insert({ name: \"a\" }).returning(\\u -> { u.id }).\n}\n";
    let (state, uri) = open_single_doc(&sqlite, "rpcql/mod_rel.rpcql", mod_rel_src);
    let items = completion_items(features::completion(
        state.get(&uri).unwrap(),
        pos_of(mod_rel_src, ").\n", 2),
    ));
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["first", "one"]);
    for item in &items {
        let detail = item.detail.as_deref().unwrap_or("");
        let doc = completion_doc(item);
        assert!(!detail.to_ascii_uppercase().contains("LIMIT"), "detail mentions LIMIT: {detail}");
        assert!(!doc.to_ascii_uppercase().contains("LIMIT"), "doc mentions LIMIT: {doc}");
    }

    // `mod int` offers `on_conflict` / `returning`, NOT `first` or `one`.
    let mod_int_src = "import schema::users;\nmodify m() {\n    users.insert({ name: \"a\" }).\n}\n";
    let (state, uri) = open_single_doc(&sqlite, "rpcql/mod_int.rpcql", mod_int_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(mod_int_src, ").\n", 2),
    ));
    assert!(labels.iter().any(|l| l == "on_conflict"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "returning"), "{labels:?}");
    assert!(!labels.iter().any(|l| l == "first" || l == "one"), "{labels:?}");

    // `mod First<S>` and `mod One<S>` offer none of the forbidden ops (even on Postgres with locking).
    let forbidden = [
        "first",
        "one",
        "returning",
        "on_conflict",
        "lock_for_update",
        "lock_for_share",
        "filter",
        "map",
    ];
    for (proj, suffix) in [
        (&sqlite, "first()."),
        (&sqlite, "one()."),
        (&pg, "first()."),
        (&pg, "one()."),
    ] {
        let src = format!(
            "import schema::users;\nmodify m() {{\n    users.insert({{ name: \"a\" }}).returning(\\u -> {{ u.id }}).{suffix}\n}}\n"
        );
        let (state, uri) = open_single_doc(proj, "rpcql/terminal.rpcql", &src);
        let labels = completion_labels(features::completion(
            state.get(&uri).unwrap(),
            pos_of(&src, suffix, suffix.len()),
        ));
        for bad in forbidden {
            assert!(!labels.iter().any(|l| l == bad), "unexpected `{bad}` for `{suffix}`: {labels:?}");
        }
        assert!(labels.is_empty(), "expected empty completion for `{suffix}`, got {labels:?}");
    }
}

#[test]
fn mod_returning_first_one_hover_and_signature_help_vs_query() {
    let proj = sqlite_project(
        "mod_ret_hover",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

modify m_first() {
    users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first()
}

modify m_one() {
    users.insert({ name: \"a\" }).returning(\\u -> { u.id }).one()
}

modify m_upd() {
    let ret = users.filter(\\u -> u.id == 1).update(\\u -> u { name: \"b\" }).returning(\\u -> { u.id });
    ret.first()
}

modify m_del() {
    users.filter(\\u -> u.id == 1).delete().returning(\\u -> { u.id }).one()
}

query q_first() {
    users.map(\\u -> { u.id }).first()
}

query q_one() {
    users.map(\\u -> { u.id }).one()
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    // `mod rel S` `.first()` / `.one()` hover & signature help show `mod First<S>` / `mod One<S>` and no `LIMIT`.
    let mf_hover = hover_text(features::hover(doc, pos_of(src, "}).first()", 3))).unwrap();
    assert!(mf_hover.contains("mod First<S>"), "{mf_hover}");
    assert!(!mf_hover.to_ascii_uppercase().contains("LIMIT"), "{mf_hover}");

    let mo_hover = hover_text(features::hover(doc, pos_of(src, "}).one()", 3))).unwrap();
    assert!(mo_hover.contains("mod One<S>"), "{mo_hover}");
    assert!(!mo_hover.to_ascii_uppercase().contains("LIMIT"), "{mo_hover}");

    let (mf_sig, mf_doc, _) = sig_label_and_doc(doc, pos_of(src, "}).first()", 9));
    assert!(mf_sig.contains("mod First<S>"), "{mf_sig}");
    assert!(!mf_doc.to_ascii_uppercase().contains("LIMIT"), "{mf_doc}");

    let (mo_sig, mo_doc, _) = sig_label_and_doc(doc, pos_of(src, "}).one()", 7));
    assert!(mo_sig.contains("mod One<S>"), "{mo_sig}");
    assert!(!mo_doc.to_ascii_uppercase().contains("LIMIT"), "{mo_doc}");

    // `update` / `delete` `.returning(...)` and variable receivers also use `mod` docs.
    let mu_hover = hover_text(features::hover(doc, pos_of(src, "ret.first()", 5))).unwrap();
    assert!(mu_hover.contains("mod First<S>") && !mu_hover.to_ascii_uppercase().contains("LIMIT"), "{mu_hover}");
    let (mu_sig, mu_doc, _) = sig_label_and_doc(doc, pos_of(src, "ret.first()", 10));
    assert!(mu_sig.contains("mod First<S>") && !mu_doc.to_ascii_uppercase().contains("LIMIT"), "{mu_sig}");

    let md_hover = hover_text(features::hover(doc, pos_of(src, "delete().returning(\\u -> { u.id }).one()", 35))).unwrap();
    assert!(md_hover.contains("mod One<S>") && !md_hover.to_ascii_uppercase().contains("LIMIT"), "{md_hover}");

    // Extra arg inside balanced parens still resolves `mod First<S>` (not `LIMIT`).
    let bad_arg_src = "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first(1) }\n";
    let (ba_state, ba_uri) = open_single_doc(&proj, "rpcql/bad_arg.rpcql", bad_arg_src);
    let (ba_sig, ba_doc, _) = sig_label_and_doc(
        ba_state.get(&ba_uri).unwrap(),
        pos_of(bad_arg_src, ".first(1)", 7),
    );
    assert!(ba_sig.contains("mod First<S>"), "{ba_sig}");
    assert!(!ba_doc.to_ascii_uppercase().contains("LIMIT"), "{ba_doc}");

    // Contrast: query `rel S` `.first()` / `.one()` still show `First<R>` / `One<R>` and mention `LIMIT`.
    let qf_hover = hover_text(features::hover(doc, pos_of(src, "users.map(\\u -> { u.id }).first()", 27))).unwrap();
    assert!(qf_hover.contains("First<R>") && !qf_hover.contains("mod First"), "{qf_hover}");
    assert!(qf_hover.contains("LIMIT 1"), "{qf_hover}");

    let qo_hover = hover_text(features::hover(doc, pos_of(src, "users.map(\\u -> { u.id }).one()", 27))).unwrap();
    assert!(qo_hover.contains("One<R>") && !qo_hover.contains("mod One"), "{qo_hover}");
    assert!(qo_hover.contains("LIMIT 2"), "{qo_hover}");

    let (qf_sig, qf_doc, _) = sig_label_and_doc(doc, pos_of(src, "users.map(\\u -> { u.id }).first()", 32));
    assert!(qf_sig.contains("First<R>") && !qf_sig.contains("mod First"), "{qf_sig}");
    assert!(qf_doc.contains("LIMIT 1"), "{qf_doc}");

    let (qo_sig, qo_doc, _) = sig_label_and_doc(doc, pos_of(src, "users.map(\\u -> { u.id }).one()", 30));
    assert!(qo_sig.contains("One<R>") && !qo_sig.contains("mod One"), "{qo_sig}");
    assert!(qo_doc.contains("LIMIT 2"), "{qo_doc}");
}

#[test]
fn mod_returning_first_one_inlay_hints_hover_truncation_and_suite_materialization() {
    let proj = sqlite_project(
        "mod_ret_hints",
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, a INTEGER NOT NULL, b INTEGER NOT NULL, c INTEGER NOT NULL, d INTEGER NOT NULL);\n",
    );
    let src = "\
import schema::wide;

modify ins_first() {
    let mf = wide.insert({ a: 1, b: 2, c: 3, d: 4 }).returning(\\r -> { r.id }).first();
    mf
}

modify ins_one() {
    let mo = wide.insert({ a: 1, b: 2, c: 3, d: 4 }).returning(\\r -> { r.id }).one();
    mo
}

modify ins_first_wide() {
    wide.insert({ a: 1, b: 2, c: 3, d: 4 }).returning(\\r -> { r.id, r.a, r.b, r.c, r.d }).first()
}

modify ins_one_wide() {
    wide.insert({ a: 1, b: 2, c: 3, d: 4 }).returning(\\r -> { r.id, r.a, r.b, r.c, r.d }).one()
}

suite s {
    db d {}
    test t() using d {
        let got_first = ins_first();
        let got_one = ins_one();
        let _got_first_wide = ins_first_wide();
        let _got_one_wide = ins_one_wide();
        assert_eq(got_first, { id: 1, });
        assert_eq(got_one, { id: 2, });
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let labels = hint_labels(features::inlay_hints(doc, full_range()));
    assert!(labels.iter().any(|l| l == " -> mod First<{id: int}>"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": mod First<{id: int}>"), "{labels:?}");
    assert!(labels.iter().any(|l| l == " -> mod One<{id: int}>"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": mod One<{id: int}>"), "{labels:?}");
    assert!(
        labels.iter().any(|l| l.starts_with(" -> mod First<{ ") && l.ends_with(", ... (+1) }>")),
        "expected truncated mod First hint: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with(" -> mod One<{ ") && l.ends_with(", ... (+1) }>")),
        "expected truncated mod One hint: {labels:?}"
    );

    // Materialized types inside `suite` `test` blocks.
    assert!(labels.iter().any(|l| l == ": Maybe<{id: int}>"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": {id: int}"), "{labels:?}");
    assert!(
        labels.iter().any(|l| l.starts_with(": Maybe<{ ") && l.ends_with(", ... (+1) }>")),
        "expected truncated materialized `mod First` hint: {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with(": { ") && l.ends_with(", ... (+1) }")),
        "expected truncated materialized `mod One` hint: {labels:?}"
    );

    let mf_hover = hover_text(features::hover(doc, pos_of(src, "let mf =", 4))).unwrap();
    assert!(mf_hover.contains("mod First<{id: int}>"), "{mf_hover}");
    let mo_hover = hover_text(features::hover(doc, pos_of(src, "let mo =", 4))).unwrap();
    assert!(mo_hover.contains("mod One<{id: int}>"), "{mo_hover}");

    let gf_hover = hover_text(features::hover(doc, pos_of(src, "let got_first =", 4))).unwrap();
    assert!(gf_hover.contains("Maybe<{id: int}>") && !gf_hover.contains("mod "), "{gf_hover}");
    let go_hover = hover_text(features::hover(doc, pos_of(src, "let got_one =", 4))).unwrap();
    assert!(go_hover.contains("{id: int}") && !go_hover.contains("mod ") && !go_hover.contains("One<"), "{go_hover}");
}

// Decision #5b: Polymorphic `mod::noop`

#[test]
fn mod_noop_semantic_tokens() {
    let proj = sqlite_project(
        "noop_sem",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

struct Holder { noop: int }

fn noop() -> int { 1 }

fn f() -> int {
    let noop = 42;
    let h = Holder { noop };
    noop + h.noop
}

modify m(skip: bool) {
    if skip {
        mod::noop
    } else {
        users.insert({ name: \"a\" })
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    let mod_tok = token_at(&tokens, pos_of(src, "mod::noop", 0)).expect("mod token");
    assert_eq!(mod_tok.token_type, TT_KEYWORD);
    assert_eq!(mod_tok.length, 3);

    let noop_kw = token_at(&tokens, pos_of(src, "mod::noop", 5)).expect("noop keyword token");
    assert_eq!(noop_kw.token_type, TT_KEYWORD);
    assert_eq!(noop_kw.length, 4);

    // User identifiers named `noop` must NOT be tagged `KEYWORD`.
    assert_eq!(token_at(&tokens, pos_of(src, "let noop = 42;", 4)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "noop + h.noop", 0)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "struct Holder { noop: int }", 16)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "fn noop()", 3)).unwrap().token_type, TT_FUNCTION);
}

#[test]
fn mod_noop_hover_resolved_and_unconstrained() {
    let proj = sqlite_project(
        "noop_hover",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

modify m_int(skip: bool) {
    if skip { mod::noop } else { users.insert({ name: \"a\" }) }
}

modify m_rel(skip: bool) {
    if skip { mod::noop } else { users.insert({ name: \"a\" }).returning(\\u -> { u.id }) }
}

modify m_first(skip: bool) {
    if skip { mod::noop } else { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first() }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let cases = [
        (0usize, "mod::noop: mod int"),
        (1usize, "mod::noop: mod rel {id: int}"),
        (2usize, "mod::noop: mod First<{id: int}>"),
    ];
    for (occ, expected_header) in cases {
        for offset in [0usize, 2, 4, 5, 8] {
            let h = hover_text(features::hover(doc, nth_pos_of(src, "mod::noop", occ, offset)))
                .unwrap_or_else(|| panic!("no hover for occ {occ} offset {offset}"));
            assert!(h.contains(expected_header), "occ {occ} offset {offset}: {h}");
            assert!(h.contains("no SQL"), "occ {occ} offset {offset}: {h}");
        }
    }

    // Unconstrained `mod::noop` must not panic and should report a no-op modification.
    let unc_src = "modify m_unc() { mod::noop }\n";
    let (unc_state, unc_uri) = open_single_doc(&proj, "rpcql/unc.rpcql", unc_src);
    let unc_doc = unc_state.get(&unc_uri).unwrap();
    let h = hover_text(features::hover(unc_doc, pos_of(unc_src, "mod::noop", 6))).unwrap();
    assert!(h.contains("mod::noop: mod _"), "{h}");
    assert!(h.contains("no SQL"), "{h}");
}

#[test]
fn mod_noop_completion_and_raw_mod_guard() {
    let proj = sqlite_project("noop_comp", "");
    let src = "\
modify m() {
    let _a = mod::;
    let _b = mod::no;
    let _c = r#mod::;
    mod::noop.
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    for (needle, off) in [("mod::;", 5), ("mod::no;", 7)] {
        let items = completion_items(features::completion(doc, pos_of(src, needle, off)));
        assert_eq!(items.len(), 1, "{needle}: {items:?}");
        assert_eq!(items[0].label, "noop");
        assert_eq!(items[0].kind, Some(CompletionItemKind::CONSTANT));
        assert!(completion_doc(&items[0]).contains("no SQL"));
    }

    // `r#mod::` must NOT offer `mod::noop`.
    let raw_mod_items = completion_items(features::completion(doc, pos_of(src, "r#mod::;", 7)));
    assert!(
        !raw_mod_items
            .iter()
            .any(|i| i.label == "noop" && i.kind == Some(CompletionItemKind::CONSTANT)),
        "`r#mod::` should not offer `mod::noop`: {raw_mod_items:?}"
    );

    // When `enum r#mod` exists, `r#mod::` offers its variants rather than `noop`.
    let enum_src = "enum r#mod { Alpha, Beta }\nfn f() { let _x = r#mod::; }\n";
    let (es, eu) = open_single_doc(&proj, "rpcql/raw_mod_enum.rpcql", enum_src);
    let labels = completion_labels(features::completion(
        es.get(&eu).unwrap(),
        pos_of(enum_src, "r#mod::;", 7),
    ));
    assert_eq!(labels, vec!["Alpha", "Beta"]);

    // Unconstrained `mod::noop.` offers nothing.
    let dot_labels = completion_labels(features::completion(doc, pos_of(src, "mod::noop.", 10)));
    assert!(dot_labels.is_empty(), "expected empty completion after `mod::noop.`, got {dot_labels:?}");
}

// Decision #6b: Bare identifier shorthand `{ id, amount }`

#[test]
fn bare_shorthand_rename_all_positions() {
    let proj = sqlite_project(
        "sh_rename",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::orders;

modify ins(id: int, amount: int) {
    orders.insert({ id, amount, name: \"x\" }).returning(\\r -> { id }).one()
}

query proj_rows(id: int) {
    orders.map(\\r -> { id, r.name })
}

query get_order() {
    orders.map(\\r -> { r.id, r.amount }).first()
}

query get_order_id() {
    orders.map(\\r -> { r.id }).first()
}

suite s {
    db d {}
    test t() using d {
        let id = 10;
        let amount = 25;
        seed orders { { id, amount, name: \"seed\" } };
        let got = get_order();
        assert_eq(got, { id, amount });
        let got1 = get_order_id();
        assert_eq(got1, { id, });
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    assert_no_diagnostics(state.get(&uri).unwrap());

    // `insert({ id, amount })` + `returning(\r -> { id })` (rename initiated on `id` param).
    let r1 = rename_single_file(&state, &uri, pos_of(src, "modify ins(id:", 11), "new_id");
    assert!(
        r1.contains("modify ins(new_id: int, amount: int)")
            && r1.contains("orders.insert({ id: new_id, amount, name: \"x\" }).returning(\\r -> { id: new_id }).one()"),
        "unexpected insert/returning rename:\n{r1}"
    );
    // Unrelated `id` in `proj_rows` and `test t` must stay unchanged.
    assert!(r1.contains("orders.map(\\r -> { id, r.name })"));
    assert!(r1.contains("seed orders { { id, amount, name: \"seed\" } };"));

    // Rename initiated directly on the `returning(\r -> { id })` shorthand gives the same result.
    let r1_from_sh = rename_single_file(&state, &uri, pos_of(src, "returning(\\r -> { id })", 18), "new_id");
    assert_eq!(r1, r1_from_sh);

    // `map(\r -> { id, r.name })` (rename initiated on the shorthand).
    let r2 = rename_single_file(&state, &uri, pos_of(src, "map(\\r -> { id, r.name })", 12), "new_id");
    assert!(
        r2.contains("query proj_rows(new_id: int)")
            && r2.contains("orders.map(\\r -> { id: new_id, r.name })"),
        "unexpected map rename:\n{r2}"
    );

    // `seed` + script `RecordLit` (`{ id, amount }` and `{ id, }`).
    let r3 = rename_single_file(&state, &uri, pos_of(src, "let id = 10;", 4), "new_id");
    assert!(
        r3.contains("let new_id = 10;")
            && r3.contains("seed orders { { id: new_id, amount, name: \"seed\" } };")
            && r3.contains("assert_eq(got, { id: new_id, amount });")
            && r3.contains("assert_eq(got1, { id: new_id, });"),
        "unexpected seed/script record rename:\n{r3}"
    );
    let r3_from_seed = rename_single_file(&state, &uri, pos_of(src, "seed orders { { id,", 16), "new_id");
    assert_eq!(r3, r3_from_seed);
    let r3_from_assert = rename_single_file(&state, &uri, pos_of(src, "assert_eq(got, { id,", 17), "new_id");
    assert_eq!(r3, r3_from_assert);

    // Every renamed document remains free of diagnostics.
    for (name, renamed) in [("r1.rpcql", r1), ("r2.rpcql", r2), ("r3.rpcql", r3)] {
        let (rs, ru) = open_single_doc(&proj, &format!("rpcql/{name}"), &renamed);
        assert_no_diagnostics(rs.get(&ru).unwrap());
    }
}

#[test]
fn bare_shorthand_navigation_and_semantic_tokens() {
    let proj = sqlite_project(
        "sh_nav",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::orders;

fn in_q(id: int, amount: int) {
    let _m = orders.insert({ id, amount, name: \"a\" }).returning(\\r -> { id });
    let _q = orders.map(\\r -> { id, r.name });
    orders.map(\\r -> { id: id })
}

query get_order() {
    orders.map(\\r -> { r.id, r.amount }).first()
}

suite s {
    db d {}
    test t() using d {
        let id = 1;
        let amount = 2;
        seed orders { { id, amount, name: \"b\" } };
        let got = get_order();
        assert_eq(got, { id, amount });
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let q_def_start = pos_of(src, "fn in_q(id:", 8);
    let q_def_range = Range::new(q_def_start, Position::new(q_def_start.line, q_def_start.character + 2));
    for pos in [
        pos_of(src, "insert({ id,", 9),
        pos_of(src, "returning(\\r -> { id })", 18),
        pos_of(src, "map(\\r -> { id, r.name })", 12),
    ] {
        let loc = scalar_location(features::goto_definition(doc, pos));
        assert_eq!(loc.uri, uri);
        assert_eq!(loc.range, q_def_range, "goto-def failed at {pos:?}");

        let refs = features::references(&state, doc, pos, true).unwrap();
        assert_eq!(refs.len(), 5, "expected def + 3 shorthands + 1 explicit value at {pos:?}: {refs:?}");
        assert!(refs.iter().any(|l| l.range == q_def_range));

        let hl = features::document_highlight(doc, pos).unwrap();
        assert_eq!(hl.len(), 5);
        assert_eq!(hl[0].kind, Some(DocumentHighlightKind::WRITE));
        assert!(hl[1..].iter().all(|h| h.kind == Some(DocumentHighlightKind::READ)));
    }

    let t_def_start = pos_of(src, "let id = 1;", 4);
    let t_def_range = Range::new(t_def_start, Position::new(t_def_start.line, t_def_start.character + 2));
    for pos in [
        pos_of(src, "seed orders { { id,", 16),
        pos_of(src, "assert_eq(got, { id,", 17),
    ] {
        let loc = scalar_location(features::goto_definition(doc, pos));
        assert_eq!(loc.range, t_def_range, "suite goto-def failed at {pos:?}");

        let refs = features::references(&state, doc, pos, true).unwrap();
        assert_eq!(refs.len(), 3, "expected def + seed + assert_eq at {pos:?}: {refs:?}");

        let hl = features::document_highlight(doc, pos).unwrap();
        assert_eq!(hl.len(), 3);
    }

    // Semantic tokens are valid, bare shorthands are `VARIABLE`, explicit key is `PROPERTY`.
    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    assert_eq!(token_at(&tokens, pos_of(src, "insert({ id,", 9)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "returning(\\r -> { id })", 18)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "map(\\r -> { id, r.name })", 12)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "seed orders { { id,", 16)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "assert_eq(got, { id,", 17)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "{ id: id }", 2)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "{ id: id }", 6)).unwrap().token_type, TT_VARIABLE);
}

#[test]
fn bare_shorthand_struct_field_rename_does_not_touch_anonymous_records() {
    let proj = sqlite_project(
        "sh_guard",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL);\n",
    );
    let src = "\
import schema::orders;

struct Order {
    id: int,
    amount: int,
}

fn f(id: int, amount: int) -> int {
    let o = Order { id, amount };
    let _m = orders.insert({ id, amount });
    let _q = orders.map(\\r -> { id, r.amount });
    o.id
}

query get_order() {
    orders.map(\\r -> { r.id, r.amount }).first()
}

suite s {
    db d {}
    test t() using d {
        let id = 1;
        let amount = 2;
        seed orders { { id, amount } };
        let got = get_order();
        assert_eq(got, { id, amount });
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let field_pos = pos_of(src, "    id: int,", 4);
    let renamed = rename_single_file(&state, &uri, field_pos, "order_id");
    assert!(renamed.contains("    order_id: int,"), "{renamed}");
    assert!(renamed.contains("let o = Order { order_id: id, amount };"), "{renamed}");
    assert!(renamed.contains("o.order_id"), "{renamed}");
    // Unrelated anonymous record shorthands must remain untouched.
    assert!(renamed.contains("orders.insert({ id, amount });"), "{renamed}");
    assert!(renamed.contains("orders.map(\\r -> { id, r.amount });"), "{renamed}");
    assert!(renamed.contains("seed orders { { id, amount } };"), "{renamed}");
    assert!(renamed.contains("assert_eq(got, { id, amount });"), "{renamed}");

    // Highlights and references on `Order.id` must also exclude anonymous shorthands.
    let hl = features::document_highlight(doc, field_pos).unwrap();
    assert_eq!(hl.len(), 3, "expected def + Order shorthand + o.id only, got {hl:?}");
    let refs = features::references(&state, doc, field_pos, true).unwrap();
    assert_eq!(refs.len(), 3, "expected 3 refs for Order.id, got {refs:?}");
}

#[test]
fn bare_shorthand_row_param_and_projection_rename() {
    let proj = sqlite_project(
        "sh_rowparam",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

query q(id: int) {
    users.map(\\r -> { id, r.name })
}

fn q_cb() {
    let mk = \\x: int -> { x };
    users.map(\\u -> mk(u.id))
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    assert_no_diagnostics(state.get(&uri).unwrap());

    let r1 = rename_single_file(&state, &uri, pos_of(src, "\\r ->", 1), "row");
    assert!(r1.contains("users.map(\\row -> { id, row.name })"), "{r1}");

    let r2 = rename_single_file(&state, &uri, pos_of(src, "\\x: int", 1), "val");
    assert!(r2.contains("let mk = \\val: int -> { x: val };"), "{r2}");
}

// Decision #7: `rowof(expr)`

#[test]
fn rowof_semantic_tokens_contextual_keyword_vs_identifier() {
    let proj = sqlite_project(
        "rowof_sem",
        "\
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, password_hash TEXT NOT NULL);
CREATE TABLE items (id INTEGER PRIMARY KEY, rowof TEXT NOT NULL);
",
    );
    let src = "\
import schema::users;
import schema::items;

type U = rowof(users);
type PublicUsers = rel rowof(users) { -password_hash };

fn f(u: rel rowof(users)) -> PublicUsers {
    let _cb: \\rowof(users) -> bool = \\r -> r.id > 0;
    u.map(\\r -> { r.id, r.name })
}

struct rowof {
    rowof: int,
}

type T = rowof;

fn use_ident() -> int {
    let rowof = 7;
    let s: T = rowof { rowof: rowof };
    s.rowof
}

query read_col() {
    items.map(\\u -> { v: u.rowof })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));

    // Type-position `rowof(...)` is tagged `KEYWORD` (length 5).
    for needle in [
        "type U = rowof(users);",
        "rel rowof(users) { -password_hash }",
        "u: rel rowof(users)",
        "\\rowof(users) -> bool",
    ] {
        let off = needle.find("rowof").unwrap();
        let tok = token_at(&tokens, pos_of(src, needle, off))
            .unwrap_or_else(|| panic!("missing token for `{needle}`"));
        assert_eq!(tok.token_type, TT_KEYWORD, "`{needle}` should be KEYWORD, got {tok:?}");
        assert_eq!(tok.length, 5);
    }

    // Non-`rowof(...)` identifier uses must NOT be tagged `KEYWORD`.
    assert_eq!(token_at(&tokens, pos_of(src, "struct rowof {", 7)).unwrap().token_type, TT_STRUCT);
    assert_eq!(token_at(&tokens, pos_of(src, "    rowof: int,", 4)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "type T = rowof;", 9)).unwrap().token_type, TT_STRUCT);
    assert_eq!(token_at(&tokens, pos_of(src, "let rowof = 7;", 4)).unwrap().token_type, TT_VARIABLE);
    assert_eq!(token_at(&tokens, pos_of(src, "s.rowof", 2)).unwrap().token_type, TT_PROPERTY);
    assert_eq!(token_at(&tokens, pos_of(src, "u.rowof", 2)).unwrap().token_type, TT_PROPERTY);
}

#[test]
fn rowof_inner_expr_hover_goto_references_and_rename() {
    let proj = sqlite_project(
        "rowof_nav",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let schema_uri = path_to_uri(&proj.path("schema.sql")).unwrap();
    let src = "\
import schema::users;

type U = rowof(users);

fn f() -> rel U {
    let base = users;
    let typed: rel rowof(base) = base;
    typed
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    // Table `users` inside `rowof(users)`.
    let users_in_rowof = pos_of(src, "rowof(users)", 6);
    let h = hover_text(features::hover(doc, users_in_rowof)).unwrap();
    assert!(h.contains("users"), "{h}");
    let loc = scalar_location(features::goto_definition(doc, users_in_rowof));
    assert_eq!(loc.uri, schema_uri);
    let user_refs = features::references(&state, doc, users_in_rowof, true).unwrap();
    assert!(
        user_refs.iter().any(|l| l.range.start == users_in_rowof),
        "expected `users` inside `rowof(users)` in references: {user_refs:?}"
    );
    assert_eq!(user_refs.len(), 3, "import + rowof(users) + let base = users: {user_refs:?}");

    // Local variable `base` inside `rowof(base)`: hover, goto-def, references, rename.
    let base_def = pos_of(src, "let base = users;", 4);
    let base_in_rowof = pos_of(src, "rowof(base)", 6);
    let bh = hover_text(features::hover(doc, base_in_rowof)).unwrap();
    assert!(bh.contains("base"), "{bh}");
    let bloc = scalar_location(features::goto_definition(doc, base_in_rowof));
    assert_eq!(bloc.uri, uri);
    assert_eq!(bloc.range.start, base_def);

    let brefs = features::references(&state, doc, base_in_rowof, true).unwrap();
    assert_eq!(brefs.len(), 3, "def + rowof(base) + rhs base: {brefs:?}");

    let renamed = rename_single_file(&state, &uri, base_in_rowof, "src_users");
    assert!(
        renamed.contains("let src_users = users;")
            && renamed.contains("let typed: rel rowof(src_users) = src_users;"),
        "{renamed}"
    );

    // Block-level `import schema::users;` works inside `rowof(users)`.
    let blk_src = "\
fn f() {
    import schema::users;
    let typed: rel rowof(users) = users;
    typed
}
";
    let (bs, bu) = open_single_doc(&proj, "rpcql/blk.rpcql", blk_src);
    let bdoc = bs.get(&bu).unwrap();
    assert_no_diagnostics(bdoc);
    assert_eq!(
        scalar_location(features::goto_definition(bdoc, pos_of(blk_src, "rowof(users)", 6))).uri,
        schema_uri
    );
}

#[test]
fn rowof_test_params_record_update_brace_and_suite_keywords() {
    let proj = sqlite_project(
        "rowof_suite",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

suite s {
    db d {}
    test t(x: rowof(users) { -id }) using d {
        seed users { { id: 1, name: x.name } };
        assert_eq(x.name, \"ada\");
    } params {
        \"only\": { name: \"ada\" },
    }
    test t_after() using d {
        assert(true);
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert_no_diagnostics(doc);

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    for (needle, off) in [
        ("test t(", 0),
        ("rowof(users)", 0),
        ("using d {", 0),
        ("seed users", 0),
        ("params {", 0),
        ("test t_after()", 0),
        ("t_after() using d", 10),
    ] {
        let tok = token_at(&tokens, pos_of(src, needle, off))
            .unwrap_or_else(|| panic!("missing token for `{needle}`"));
        assert_eq!(tok.token_type, TT_KEYWORD, "`{needle}` should be KEYWORD, got {tok:?}");
    }
}

#[test]
fn rowof_completion_in_type_position() {
    let proj = sqlite_project(
        "rowof_comp",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
import schema::users;

type U = 
fn f(x: ) {}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    for (needle, off) in [("type U = ", 9), ("fn f(x: )", 8)] {
        let items = completion_items(features::completion(doc, pos_of(src, needle, off)));
        let rowof = items
            .iter()
            .find(|i| i.label == "rowof")
            .unwrap_or_else(|| panic!("missing `rowof` completion at `{needle}`"));
        assert_eq!(rowof.kind, Some(CompletionItemKind::KEYWORD));
    }
}

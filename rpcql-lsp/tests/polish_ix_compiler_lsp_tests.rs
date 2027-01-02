use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::notification::{
    DidChangeTextDocument, DidOpenTextDocument, Exit, Notification as _, PublishDiagnostics,
};
use lsp_types::request::{Request as _, Shutdown};
use lsp_types::{
    CompletionItem, CompletionResponse, Diagnostic, DidChangeTextDocumentParams,
    DidOpenTextDocumentParams, DocumentHighlightKind, DocumentSymbol, DocumentSymbolResponse,
    GotoDefinitionResponse, Hover, HoverContents, InlayHintLabel, Location, MarkupContent,
    Position, PublishDiagnosticsParams, Range, SemanticTokensResult,
    TextDocumentContentChangeEvent, TextDocumentItem, Uri, VersionedTextDocumentIdentifier,
};
use rpcql_compiler::infer::InfType;
use rpcql_compiler::semantics::DotCompletion;
use rpcql_core::{EnumId, LineIndex, Span, StructId};
use rpcql_lsp::features;
use rpcql_lsp::state::{WorldState, diagnostics_for};
use rpcql_lsp::util::path_to_uri;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const FULL_RANGE: Range = Range {
    start: Position {
        line: 0,
        character: 0,
    },
    end: Position {
        line: 100_000,
        character: 0,
    },
};

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_ix_compiler_lsp_{name}_{}_{n}",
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
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn byte_of(src: &str, needle: &str, offset_in_needle: usize) -> usize {
    src.find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in:\n{src}"))
        + offset_in_needle
}

fn pos_of(src: &str, needle: &str, offset_in_needle: usize) -> Position {
    let byte = byte_of(src, needle, offset_in_needle);
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

fn range_of(src: &str, needle: &str) -> Range {
    let start = byte_of(src, needle, 0);
    let end = start + needle.len();
    let idx = LineIndex::new(src);
    let (sl, sc) = idx.line_col_utf16(src, start);
    let (el, ec) = idx.line_col_utf16(src, end);
    Range::new(Position::new(sl, sc), Position::new(el, ec))
}

fn hover_text(hover: Option<Hover>) -> String {
    let h = hover.expect("expected hover result");
    match h.contents {
        HoverContents::Markup(MarkupContent { value, .. }) => value,
        other => panic!("unexpected hover contents: {other:?}"),
    }
}

fn completion_items(resp: Option<CompletionResponse>) -> Vec<CompletionItem> {
    match resp.expect("expected completion response") {
        CompletionResponse::Array(items) => items,
        CompletionResponse::List(list) => list.items,
    }
}

fn completion_labels(resp: Option<CompletionResponse>) -> Vec<String> {
    completion_items(resp)
        .into_iter()
        .map(|i| i.label)
        .collect()
}

fn hint_labels(hints: Vec<lsp_types::InlayHint>) -> Vec<String> {
    hints
        .into_iter()
        .map(|h| match h.label {
            InlayHintLabel::String(s) => s,
            InlayHintLabel::LabelParts(parts) => parts.into_iter().map(|p| p.value).collect(),
        })
        .collect()
}

fn goto_scalar(resp: Option<GotoDefinitionResponse>) -> Location {
    match resp.expect("expected goto_definition result") {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected scalar location, got {other:?}"),
    }
}

fn decode_semantic_tokens(res: SemanticTokensResult) -> Vec<(u32, u32, u32, u32, u32)> {
    let SemanticTokensResult::Tokens(tokens) = res else {
        panic!("expected full semantic tokens");
    };
    let mut out = Vec::with_capacity(tokens.data.len());
    let mut line = 0u32;
    let mut start = 0u32;
    for tok in tokens.data {
        line += tok.delta_line;
        start = if tok.delta_line == 0 {
            start + tok.delta_start
        } else {
            tok.delta_start
        };
        out.push((
            line,
            start,
            tok.length,
            tok.token_type,
            tok.token_modifiers_bitset,
        ));
    }
    out
}

fn token_type_index(name: &str) -> u32 {
    let legend = features::semantic_tokens_legend();
    legend
        .token_types
        .iter()
        .position(|t| t.as_str() == name)
        .unwrap_or_else(|| panic!("unknown token type `{name}`")) as u32
}

fn setup_sqlite_project(name: &str, schema: &str) -> (TempProject, Uri) {
    let proj = TempProject::new(name);
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let schema_path = proj.write("schema.sql", schema);
    let schema_uri = path_to_uri(&schema_path).unwrap();
    (proj, schema_uri)
}

fn diags_for_uri<'a>(updates: &'a [(Uri, Vec<Diagnostic>)], uri: &Uri) -> &'a [Diagnostic] {
    updates
        .iter()
        .rev()
        .find(|(u, _)| u == uri)
        .map(|(_, ds)| ds.as_slice())
        .unwrap_or(&[])
}

fn check_symbol_ranges_nested(syms: &[DocumentSymbol]) {
    for s in syms {
        assert!(
            s.range.start <= s.selection_range.start && s.selection_range.end <= s.range.end,
            "symbol `{}` range {:?} does not contain selection_range {:?}",
            s.name,
            s.range,
            s.selection_range
        );
        if let Some(children) = &s.children {
            check_symbol_ranges_nested(children);
        }
    }
}

fn recv_diagnostics(client: &Connection) -> PublishDiagnosticsParams {
    loop {
        match client.receiver.recv().unwrap() {
            Message::Notification(n) if n.method == PublishDiagnostics::METHOD => {
                return serde_json::from_value(n.params).unwrap();
            }
            _ => continue,
        }
    }
}

fn send_shutdown_and_exit(client: &Connection, id: i32) {
    let req = Request::new(RequestId::from(id), Shutdown::METHOD.to_string(), ());
    client.sender.send(Message::Request(req)).unwrap();
    loop {
        match client.receiver.recv().unwrap() {
            Message::Response(resp) if resp.id == RequestId::from(id) => break,
            Message::Notification(_) => continue,
            other => panic!("unexpected message waiting for shutdown: {other:?}"),
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            Exit::METHOD.to_string(),
            (),
        )))
        .unwrap();
}

// ============================================================================
// Multi-file module graph: submodules, aliases, re-exports, goto-def, refs, rename
// ============================================================================

#[test]
fn multi_file_submodule_goto_def_references_and_rename() {
    let (proj, _) = setup_sqlite_project(
        "submodule_graph",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );

    let ab_src = "\
/// Domain item.
struct Item {
    id: int,
}

enum Mode {
    Fast,
    Slow,
}

type UserId = int;

fn helper(x: UserId) -> int {
    x + 1
}

query fetch() {
    schema::users.map(\\u -> { id: u.id })
}

modify remove(target_id: int) {
    schema::users.filter(\\u -> u.id == target_id).delete()
}
";
    let queries_src = "\
import a::b::Item as I;
import a::b::Mode as M;
import a::b::UserId as Uid;
import a::b::fetch as get_all;
import a::b::remove as del_one;

fn wrap(it: I, opt: Maybe<I>, uid: Uid, m: M) -> int {
    let I { id } = it;
    let from_match = match it {
        I { id } => id,
    };
    let from_if_let = if let I { id } = opt { id } else { 0 };
    let bonus = match m {
        M::Fast => 1,
        M::Slow => 2,
    };
    alias_user::call_helper(uid) + id + from_match + from_if_let + bonus
}
";
    // Sibling submodule importing `a::b` via alias (no duplicate entry-point export).
    let alias_user_src = "\
import a::b as ab;

fn call_helper(uid: int) -> int {
    ab::helper(uid)
}
";
    // Closed consumer referencing the nested submodule inline without explicit imports.
    let consumer_src = "\
fn inline_use(id: int) -> int {
    let it = a::b::Item { id };
    let _m = a::b::Mode::Fast;
    a::b::helper(it.id)
}
";

    let ab_path = proj.write("rpcql/a/b.rpcql", ab_src);
    let alias_user_path = proj.write("rpcql/alias_user.rpcql", alias_user_src);
    let queries_path = proj.write("rpcql/queries.rpcql", queries_src);
    let consumer_path = proj.write("rpcql/sub/consumer.rpcql", consumer_src);

    let ab_uri = path_to_uri(&ab_path).unwrap();
    let alias_user_uri = path_to_uri(&alias_user_path).unwrap();
    let queries_uri = path_to_uri(&queries_path).unwrap();
    let consumer_uri = path_to_uri(&consumer_path).unwrap();

    let mut state = WorldState::new();
    let d1 = state.open_doc(ab_uri.clone(), 1, ab_src.to_string());
    assert!(diags_for_uri(&d1, &ab_uri).is_empty(), "{d1:?}");
    let d_au = state.open_doc(alias_user_uri.clone(), 1, alias_user_src.to_string());
    assert!(diags_for_uri(&d_au, &alias_user_uri).is_empty(), "{d_au:?}");
    let d2 = state.open_doc(queries_uri.clone(), 1, queries_src.to_string());
    assert!(diags_for_uri(&d2, &queries_uri).is_empty(), "{d2:?}");

    let qdoc = state.get(&queries_uri).unwrap();
    let audoc = state.get(&alias_user_uri).unwrap();
    let abdoc = state.get(&ab_uri).unwrap();

    // Goto-definition on nested module prefix and module alias jumps to `a/b.rpcql:0:0`.
    for (needle, off) in [
        ("import a::b as ab", 7),
        ("import a::b as ab", 10),
        ("import a::b as ab", 15),
        ("ab::helper", 1),
    ] {
        let loc = goto_scalar(features::goto_definition(audoc, pos_of(alias_user_src, needle, off)));
        assert_eq!(loc.uri, ab_uri, "needle `{needle}`");
        assert_eq!(loc.range.start, Position::new(0, 0));
    }

    // Goto-definition on aliased types, enum variants, functions, queries, and modifies.
    let item_def = range_of(ab_src, "Item");
    assert_eq!(
        goto_scalar(features::goto_definition(qdoc, pos_of(queries_src, "it: I,", 4))),
        Location::new(ab_uri.clone(), item_def)
    );
    assert_eq!(
        goto_scalar(features::goto_definition(qdoc, pos_of(queries_src, "M::Fast", 4))),
        Location::new(ab_uri.clone(), range_of(ab_src, "Fast"))
    );
    assert_eq!(
        goto_scalar(features::goto_definition(audoc, pos_of(alias_user_src, "ab::helper", 5))),
        Location::new(ab_uri.clone(), range_of(ab_src, "helper"))
    );
    assert_eq!(
        goto_scalar(features::goto_definition(qdoc, pos_of(queries_src, "a::b::fetch", 6))),
        Location::new(ab_uri.clone(), range_of(ab_src, "fetch"))
    );
    assert_eq!(
        goto_scalar(features::goto_definition(qdoc, pos_of(queries_src, "a::b::remove", 6))),
        Location::new(ab_uri.clone(), range_of(ab_src, "remove"))
    );

    // References to `Mode::Fast` span `a/b.rpcql` (def), `queries.rpcql` (`M::Fast`), and closed `consumer.rpcql`.
    let fast_refs = features::references(&state, abdoc, pos_of(ab_src, "Fast", 1), true).unwrap();
    assert_eq!(fast_refs.len(), 3, "{fast_refs:?}");
    assert!(fast_refs.iter().any(|l| l.uri == consumer_uri));

    // Rename `Mode::Fast` -> `Quick` updates all 3 files.
    let fast_edit = features::rename(&state, abdoc, pos_of(ab_src, "Fast", 1), "Quick")
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    assert_eq!(fast_edit.get(&ab_uri).map(Vec::len), Some(1));
    assert_eq!(fast_edit.get(&queries_uri).map(Vec::len), Some(1));
    assert_eq!(fast_edit.get(&consumer_uri).map(Vec::len), Some(1));

    // Rename `Item.id` -> `item_id` expands shorthands in `let`, `match`, `if let`, and closed consumer literal.
    let field_edit = features::rename(&state, abdoc, pos_of(ab_src, "id: int", 0), "item_id")
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    let q_edits = field_edit.get(&queries_uri).unwrap();
    assert_eq!(q_edits.len(), 3, "{q_edits:?}");
    assert!(
        q_edits.iter().all(|e| e.new_text == "item_id: id"),
        "{q_edits:?}"
    );
    let c_edits = field_edit.get(&consumer_uri).unwrap();
    assert_eq!(c_edits.len(), 2, "{c_edits:?}");
    assert!(c_edits.iter().any(|e| e.new_text == "item_id: id"));
    assert!(c_edits.iter().any(|e| e.new_text == "item_id"));

    // Rename `remove` (modify) updates both `a/b.rpcql` and `import a::b::remove as del_one;` leaving `del_one`.
    let mod_edit = features::rename(&state, abdoc, pos_of(ab_src, "modify remove", 8), "delete_one")
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    assert_eq!(mod_edit.get(&ab_uri).map(Vec::len), Some(1));
    let qm = mod_edit.get(&queries_uri).unwrap();
    assert_eq!(qm.len(), 1);
    assert_eq!(qm[0].range, range_of(queries_src, "remove"));

    // Rename `UserId` (type alias) updates `a/b.rpcql` and `import a::b::UserId as Uid;` leaving `Uid`.
    let ta_edit = features::rename(&state, abdoc, pos_of(ab_src, "type UserId", 6), "AccountId")
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    assert_eq!(ta_edit.get(&ab_uri).map(Vec::len), Some(2));
    assert_eq!(ta_edit.get(&queries_uri).map(Vec::len), Some(1));

    // Rename through an unsaved overlay edit in `a/b.rpcql` still finds closed `consumer.rpcql`.
    let ab_edited = format!("\n\n{ab_src}");
    state.update_doc(&ab_uri, 2, ab_edited.clone());
    let abdoc2 = state.get(&ab_uri).unwrap();
    let helper_edit = features::rename(&state, abdoc2, pos_of(&ab_edited, "fn helper", 4), "assist")
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
    assert_eq!(helper_edit.get(&ab_uri).unwrap()[0].range.start.line, 14);
    assert_eq!(helper_edit.get(&alias_user_uri).map(Vec::len), Some(1));
    assert_eq!(helper_edit.get(&consumer_uri).map(Vec::len), Some(1));

    // Module symbols are not renameable.
    let audoc2 = state.get(&alias_user_uri).unwrap();
    assert!(features::prepare_rename(audoc2, pos_of(alias_user_src, "ab::helper", 0)).is_none());
    assert!(features::rename(&state, audoc2, pos_of(alias_user_src, "ab::helper", 0), "xy").is_err());
}

#[test]
fn multi_file_alias_rename_rejected_on_struct_enum_and_type_alias() {
    let (proj, _) = setup_sqlite_project("alias_reject", "");
    let common_src = "struct Boxed { v: int }\nenum Flag { On }\ntype Num = int;\n";
    let queries_src = "\
import common::Boxed as B;
import common::Flag as F;
import common::Num as N;

fn use_all(n: N) -> B {
    let _f = F::On;
    B { v: n }
}
";
    proj.write("rpcql/common.rpcql", common_src);
    let q_path = proj.write("rpcql/queries.rpcql", queries_src);
    let q_uri = path_to_uri(&q_path).unwrap();

    let mut state = WorldState::new();
    let diags = state.open_doc(q_uri.clone(), 1, queries_src.to_string());
    assert!(diags_for_uri(&diags, &q_uri).is_empty(), "{diags:?}");
    let qdoc = state.get(&q_uri).unwrap();

    for (needle, off) in [("-> B", 3), ("F::On", 0), ("n: N", 3), ("B { v:", 0)] {
        let pos = pos_of(queries_src, needle, off);
        assert!(
            features::prepare_rename(qdoc, pos).is_none(),
            "prepare_rename should reject alias at `{needle}`"
        );
        let err = features::rename(&state, qdoc, pos, "Renamed").unwrap_err();
        assert!(err.contains("alias"), "expected alias error, got: {err}");
    }
}

#[test]
fn multi_file_namespace_dir_self_import_and_reserved_schema() {
    let (proj, _) = setup_sqlite_project("mod_errors", "");
    proj.write("rpcql/ns/leaf.rpcql", "fn ok() -> int { 1 }\n");
    let q_src = "import ns;\n";
    let q_path = proj.write("rpcql/queries.rpcql", q_src);
    let q_uri = path_to_uri(&q_path).unwrap();

    let self_src = "import self_mod;\n";
    let self_path = proj.write("rpcql/self_mod.rpcql", self_src);
    let self_uri = path_to_uri(&self_path).unwrap();

    let mut state = WorldState::new();
    let q_updates = state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let q_diags = diags_for_uri(&q_updates, &q_uri);
    assert!(
        q_diags.iter().any(|d| d.message.contains("cannot find module `ns`")),
        "{q_diags:?}"
    );
    assert_eq!(q_diags[0].range, range_of(q_src, "import ns;"));

    let s_updates = state.open_doc(self_uri.clone(), 1, self_src.to_string());
    let s_diags = diags_for_uri(&s_updates, &self_uri);
    assert!(
        s_diags.iter().any(|d| d.message.contains("circular module import")),
        "{s_diags:?}"
    );

    // Adding `schema.rpcql` produces the reserved-module diagnostic at `(0, 0)..(0, 0)`.
    proj.write("rpcql/schema.rpcql", "fn bad() -> int { 1 }\n");
    let q_updates2 = state.save_doc(&q_uri);
    let q_diags2 = diags_for_uri(&q_updates2, &q_uri);
    let reserved = q_diags2
        .iter()
        .find(|d| d.message.contains("schema.rpcql"))
        .expect("expected reserved schema.rpcql diagnostic");
    assert_eq!(reserved.range, Range::new(Position::new(0, 0), Position::new(0, 0)));
}

#[test]
fn multi_file_entry_reexport_duplicate_and_unprojected_note() {
    let (proj, _) = setup_sqlite_project(
        "reexport",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let sub_src = "query unproj() { schema::users }\n";
    proj.write("rpcql/sub.rpcql", sub_src);

    let q_dup = "import sub::unproj;\nimport sub;\n";
    let q_path = proj.write("rpcql/queries.rpcql", q_dup);
    let q_uri = path_to_uri(&q_path).unwrap();

    let mut state = WorldState::new();
    let updates = state.open_doc(q_uri.clone(), 1, q_dup.to_string());
    let ds = diags_for_uri(&updates, &q_uri);
    let dup = ds
        .iter()
        .find(|d| d.message.contains("already exported"))
        .unwrap_or_else(|| panic!("expected duplicate export error, got {ds:?}"));
    assert_eq!(dup.range, range_of(q_dup, "import sub;"));

    // Remove duplicate import so analysis runs and reports unprojected query with `note:`.
    let q_single = "import sub;\n";
    let updates2 = state.update_doc(&q_uri, 2, q_single.to_string());
    let ds2 = diags_for_uri(&updates2, &q_uri);
    let unproj = ds2
        .iter()
        .find(|d| d.message.contains("explicitly project"))
        .unwrap_or_else(|| panic!("expected unprojected query error, got {ds2:?}"));
    assert!(unproj.message.contains("\nnote: "), "{unproj:?}");
}

// ============================================================================
// Cross-file edit propagation across LSP handlers
// ============================================================================

#[test]
fn cross_file_edits_propagate_to_diagnostics_hover_completions_hints_and_tokens() {
    let (proj, _) = setup_sqlite_project(
        "propagate",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);\n",
    );

    let common_v1 = "\
fn value() -> int {
    42
}

fn user_rows() {
    schema::users.map(\\u -> { id: u.id, email: u.email })
}
";
    let queries_src = "\
fn check() {
    let v = common::value();
    let _sum = v + 1;
    let _q = common::user_rows().filter(\\r -> r.id > 0);
    let _later = common::added();
}
";
    let queries_comp = "\
fn check() {
    let _q = common::user_rows().filter(\\r -> r. );
}
";

    let common_path = proj.write("rpcql/common.rpcql", common_v1);
    let queries_path = proj.write("rpcql/queries.rpcql", queries_src);
    let common_uri = path_to_uri(&common_path).unwrap();
    let queries_uri = path_to_uri(&queries_path).unwrap();

    let mut state = WorldState::new();
    state.open_doc(common_uri.clone(), 1, common_v1.to_string());
    let init = state.open_doc(queries_uri.clone(), 1, queries_src.to_string());
    assert!(
        diags_for_uri(&init, &queries_uri)
            .iter()
            .any(|d| d.message.contains("added")),
        "expected unknown `common::added` before edit: {init:?}"
    );

    let qdoc = state.get(&queries_uri).unwrap();
    assert!(hover_text(features::hover(qdoc, pos_of(queries_src, "let v =", 4))).contains("v: int"));
    let hints_v1 = hint_labels(features::inlay_hints(qdoc, FULL_RANGE));
    assert!(hints_v1.iter().any(|l| l == ": int"), "{hints_v1:?}");

    let fn_tt = token_type_index("function");
    let added_pos = pos_of(queries_src, "common::added", 8);
    let toks_v1 = decode_semantic_tokens(features::semantic_tokens_full(qdoc));
    assert!(
        !toks_v1
            .iter()
            .any(|&(l, s, _, tt, _)| l == added_pos.line && s == added_pos.character && tt == fn_tt),
        "unresolved `added` should not be tagged as function"
    );

    // Edit `common.rpcql`: change `value()` to return `text`, rename record field `email` -> `mail`, add `added()`.
    let common_v2 = "\
fn value() -> text {
    \"hi\"
}

fn user_rows() {
    schema::users.map(\\u -> { id: u.id, mail: u.email })
}

fn added() -> int {
    7
}
";
    let updates = state.update_doc(&common_uri, 2, common_v2.to_string());
    let q_diags = diags_for_uri(&updates, &queries_uri);
    assert!(
        !q_diags.iter().any(|d| d.message.contains("added")),
        "`common::added` should now resolve: {q_diags:?}"
    );
    assert!(
        q_diags.iter().any(|d| d.message.contains("text") || d.message.contains("numeric") || d.message.contains("+")),
        "expected type error on `v + 1` after changing `value()` to `text`: {q_diags:?}"
    );

    let qdoc2 = state.get(&queries_uri).unwrap();
    assert!(
        hover_text(features::hover(qdoc2, pos_of(queries_src, "let v =", 4))).contains("v: text")
    );
    let hints_v2 = hint_labels(features::inlay_hints(qdoc2, FULL_RANGE));
    assert!(hints_v2.iter().any(|l| l == ": text"), "{hints_v2:?}");
    let toks_v2 = decode_semantic_tokens(features::semantic_tokens_full(qdoc2));
    assert!(
        toks_v2
            .iter()
            .any(|&(l, s, _, tt, _)| l == added_pos.line && s == added_pos.character && tt == fn_tt),
        "resolved `added` should now be tagged as function"
    );

    // Verify dot-completion in importer reflects the renamed field `mail` (not `email`).
    state.update_doc(&queries_uri, 2, queries_comp.to_string());
    let qdoc3 = state.get(&queries_uri).unwrap();
    let labels = completion_labels(features::completion(
        qdoc3,
        pos_of(queries_comp, "r. )", 2),
    ));
    assert!(labels.contains(&"mail".to_string()), "{labels:?}");
    assert!(!labels.contains(&"email".to_string()), "{labels:?}");
}

#[test]
fn cross_file_edit_publishes_sibling_diagnostics_over_lsp_connection() {
    let (proj, _) = setup_sqlite_project("propagate_conn", "");
    let lib_src = "fn num() -> int { 1 }\n";
    let main_src = "fn main_fn() -> int { lib::num() }\n";
    let lib_uri = path_to_uri(&proj.write("rpcql/lib.rpcql", lib_src)).unwrap();
    let main_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", main_src)).unwrap();

    let (server, client) = Connection::memory();
    let handle = thread::spawn(move || rpcql_lsp::run_loop(&server).unwrap());

    for (uri, text) in [(&lib_uri, lib_src), (&main_uri, main_src)] {
        client
            .sender
            .send(Message::Notification(Notification::new(
                DidOpenTextDocument::METHOD.to_string(),
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri: uri.clone(),
                        language_id: "rpcql".to_string(),
                        version: 1,
                        text: text.to_string(),
                    },
                },
            )))
            .unwrap();
    }
    // Opening `lib` publishes 1, opening `main` publishes 2 (`main` + sibling `lib`).
    for _ in 0..3 {
        let p = recv_diagnostics(&client);
        assert!(p.diagnostics.is_empty(), "{p:?}");
    }

    // Break return type of `lib::num`.
    client
        .sender
        .send(Message::Notification(Notification::new(
            DidChangeTextDocument::METHOD.to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: lib_uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "fn num() -> text { \"x\" }\n".to_string(),
                }],
            },
        )))
        .unwrap();
    let p1 = recv_diagnostics(&client);
    let p2 = recv_diagnostics(&client);
    let main_pub = if p1.uri == main_uri { p1 } else { p2 };
    assert_eq!(main_pub.uri, main_uri);
    assert!(
        !main_pub.diagnostics.is_empty(),
        "expected sibling diagnostic on `queries.rpcql` after changing `lib::num`"
    );

    send_shutdown_and_exit(&client, 1);
    handle.join().unwrap();
}

// ============================================================================
// Diagnostic span accuracy & UTF-8 / CRLF byte-to-UTF-16 mapping
// ============================================================================

#[test]
fn diagnostic_spans_utf8_and_crlf_across_lexer_parser_checker_module_and_analysis() {
    let (proj, _) = setup_sqlite_project(
        "diag_utf16",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    proj.write("rpcql/common.rpcql", "fn existing() -> int { 1 }\n");
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", "")).unwrap();
    let mut state = WorldState::new();

    // Lexer: unexpected `?` and unexpected 4-byte emoji `🎉` after CRLF and 2/3/4-byte UTF-8.
    let lex_src = "// hé中🎉\r\nfn f() {\r\n    let s = \"é中🎉\"; ?\r\n    let t = \"a🎉b\"; 🚀\r\n}\r\n";
    let u = state.open_doc(q_uri.clone(), 1, lex_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    let qmark = ds.iter().find(|d| d.message.contains("unexpected `?`")).unwrap();
    assert_eq!(qmark.range, range_of(lex_src, "?"));
    assert_eq!(qmark.range.start.line, 2);
    // `    let s = "é中🎉"; ` -> 13 ASCII + `é`(1) + `中`(1) + `🎉`(2) + `"; `(3) = 20 UTF-16 units.
    assert_eq!(qmark.range.start.character, 20);
    let rocket = ds.iter().find(|d| d.message.contains("🚀")).unwrap();
    assert_eq!(rocket.range, range_of(lex_src, "🚀"));
    assert_eq!(rocket.range.end.character - rocket.range.start.character, 2);

    // Parser: non-associative comparison after emoji on CRLF line.
    let parse_src = "fn p() -> bool {\r\n    let s = \"🎉🎉\";\r\n    let _c = 1 < 2 < 3;\r\n    true\r\n}\r\n";
    let u = state.update_doc(&q_uri, 2, parse_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    assert!(!ds.is_empty(), "expected parser error");
    assert_eq!(ds[0].range.start.line, 2);

    // Checker: unknown identifier and unknown column with multibyte UTF-8 on same CRLF line.
    let chk_src = "query c() {\r\n    let _s = \"🎉é中\"; let _x = missing_var;\r\n    schema::users.filter(\\r -> r.id == 1 && \"🎉\" == \"🎉\" && r.no_col == 1).map(\\r -> { id: r.id })\r\n}\r\n";
    let u = state.update_doc(&q_uri, 3, chk_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    let mv = ds.iter().find(|d| d.message.contains("missing_var")).unwrap();
    assert_eq!(mv.range, range_of(chk_src, "missing_var"));
    assert_eq!(mv.range.start.line, 1);
    let nc = ds.iter().find(|d| d.message.contains("no_col")).unwrap();
    assert_eq!(nc.range, range_of(chk_src, "no_col"));
    assert_eq!(nc.range.start.line, 2);

    // Module loader: missing module & missing item after CRLF and emoji comment.
    let mod_src = "// 🎉\r\nimport no_such_mod;\r\nimport common::no_such_item;\r\n";
    let u = state.update_doc(&q_uri, 4, mod_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    let mm = ds.iter().find(|d| d.message.contains("no_such_mod")).unwrap();
    assert_eq!(mm.range, range_of(mod_src, "import no_such_mod;"));
    let mi = ds.iter().find(|d| d.message.contains("no_such_item")).unwrap();
    assert_eq!(mi.range, range_of(mod_src, "no_such_item"));

    // Analysis: unprojected query and unfiltered delete in entry file after CRLF + emoji.
    let ana_src = "// 🎉中é\r\nquery raw_users() { schema::users }\r\nmodify wipe() { schema::users.delete() }\r\n";
    let u = state.update_doc(&q_uri, 5, ana_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    let unproj = ds.iter().find(|d| d.message.contains("explicitly project")).unwrap();
    assert_eq!(unproj.range, range_of(ana_src, "raw_users"));
    let del = ds.iter().find(|d| d.message.contains("delete")).unwrap();
    assert_eq!(del.range, range_of(ana_src, "wipe"));
}

// ============================================================================
// Inline `schema::table` references & pointer auto-deref dot completion
// ============================================================================

#[test]
fn inline_schema_table_across_hover_goto_completion_references_and_rename() {
    let (proj, schema_uri) = setup_sqlite_project(
        "inline_schema",
        "CREATE TABLE users (\n    id INTEGER PRIMARY KEY,\n    name TEXT NOT NULL DEFAULT 'anon'\n);\nCREATE TABLE orders (\n    id INTEGER PRIMARY KEY,\n    user_id INTEGER NOT NULL,\n    total INTEGER NOT NULL\n);\n",
    );
    let q_src = "\
struct Filter {
    min_id: int,
}

fn count_like(u: typeof(schema::users)) {
    u.map(\\r -> { id: r.id })
}

query list_inline() {
    let base = schema::users;
    base.left_join(schema::orders, \\(u, o) -> u.id == o.user_id, \\(u, o) -> { id: u.id, total: o.total })
}

query via_block_import() {
    import schema::users;
    users.map(\\u -> { id: u.id })
}
";
    let closed_src = "\
import schema::users;
query other_q() {
    users.map(\\u -> { id: u.id })
}
";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();
    let closed_uri = path_to_uri(&proj.write("rpcql/closed.rpcql", closed_src)).unwrap();

    let mut state = WorldState::new();
    let u = state.open_doc(q_uri.clone(), 1, q_src.to_string());
    assert!(diags_for_uri(&u, &q_uri).is_empty(), "{u:?}");
    let qdoc = state.get(&q_uri).unwrap();

    // Hover on inline `schema::users` shows table definition with DEFAULT marker.
    let hv = hover_text(features::hover(qdoc, pos_of(q_src, "base = schema::users", 16)));
    assert!(hv.contains("table users"), "{hv}");
    assert!(hv.contains("/* DEFAULT */"), "{hv}");

    // Goto-definition on inline `schema::users` and `typeof(schema::users)` jumps to `schema.sql`.
    let loc1 = goto_scalar(features::goto_definition(qdoc, pos_of(q_src, "base = schema::users", 16)));
    assert_eq!(loc1.uri, schema_uri);
    assert_eq!(loc1.range.start.line, 0);
    let loc2 = goto_scalar(features::goto_definition(qdoc, pos_of(q_src, "typeof(schema::users)", 16)));
    assert_eq!(loc2.uri, schema_uri);

    // References unify inline `schema::users`, `typeof(schema::users)`, block-imported `users` (import + use), and closed `import schema::users;` + use.
    let refs = features::references(&state, qdoc, pos_of(q_src, "base = schema::users", 16), true).unwrap();
    assert_eq!(refs.iter().filter(|l| l.uri == q_uri).count(), 4, "{refs:?}");
    assert_eq!(refs.iter().filter(|l| l.uri == closed_uri).count(), 2, "{refs:?}");

    // Document highlight finds all 4 `users` occurrences in `queries.rpcql`.
    let hl = features::document_highlight(qdoc, pos_of(q_src, "base = schema::users", 16)).unwrap();
    assert_eq!(hl.len(), 4, "{hl:?}");

    // Rename is rejected on inline `schema::users`.
    assert!(features::prepare_rename(qdoc, pos_of(q_src, "base = schema::users", 16)).is_none());
    assert!(features::rename(&state, qdoc, pos_of(q_src, "base = schema::users", 16), "accounts").is_err());

    // Both inline `schema::` and `import schema::` completions omit `*`, `schema::users.` gives rel ops,
    // `left_join` right-hand side `o.` gives `Maybe<...>`, and `*Filter` auto-derefs on `p.`.
    // Test each incomplete snippet separately so parse errors in one item don't mask another.
    let imp_src = "import schema::\n";
    state.update_doc(&q_uri, 2, imp_src.to_string());
    let imp_labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(imp_src, "import schema::", 15),
    ));
    assert!(!imp_labels.contains(&"*".to_string()), "{imp_labels:?}");
    assert!(imp_labels.contains(&"users".to_string()));
    assert!(imp_labels.contains(&"orders".to_string()));

    let expr_src = "fn c1() { let _ = schema:: }\n";
    state.update_doc(&q_uri, 3, expr_src.to_string());
    let expr_labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(expr_src, "let _ = schema::", 16),
    ));
    assert!(!expr_labels.contains(&"*".to_string()), "{expr_labels:?}");
    assert!(expr_labels.contains(&"users".to_string()));

    let rel_src = "fn c2() { let _ = schema::users. ; }\n";
    state.update_doc(&q_uri, 4, rel_src.to_string());
    let rel_labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(rel_src, "schema::users.", 14),
    ));
    assert!(rel_labels.contains(&"filter".to_string()), "{rel_labels:?}");
    assert!(rel_labels.contains(&"map".to_string()), "{rel_labels:?}");

    let lj_src = "fn c3() { let _ = schema::users.left_join(schema::orders, \\(u, o) -> u.id == o.user_id, \\(u, o) -> { id: u.id, t: o. }); }\n";
    state.update_doc(&q_uri, 5, lj_src.to_string());
    let lj_items = completion_items(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(lj_src, "t: o. }", 5),
    ));
    let total_item = lj_items.iter().find(|i| i.label == "total").expect("expected `total`");
    assert_eq!(total_item.detail.as_deref(), Some("Maybe<int>"));

    let ptr_src = "struct Filter { min_id: int }\nfn c4() { let p = &Filter { min_id: 1 }; let _ = p. ; }\n";
    state.update_doc(&q_uri, 6, ptr_src.to_string());
    let ptr_labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(ptr_src, "let _ = p. ;", 10),
    ));
    assert_eq!(ptr_labels, vec!["min_id".to_string()]);
}

// ============================================================================
// Suite contextual keywords vs same-named identifiers outside suites
// ============================================================================

#[test]
fn suite_contextual_keywords_as_regular_identifiers_outside_suites() {
    let (proj, _) = setup_sqlite_project(
        "ctx_kw_outside",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
struct Params {
    db: int,
    test: int,
    using: int,
    from: int,
    params: int,
    seed: int,
}

fn db(test: int, using: int, from: int, params: int) {
    let seed = test + using + from + params;
    seed
}

fn caller() {
    let _r = db(1, 2, 3, 4);
    let p = Params { db: 1, test: 2, using: 3, from: 4, params: 5, seed: 6 };
    p.using + p.params
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();

    let kw_tt = token_type_index("keyword");
    let toks = decode_semantic_tokens(features::semantic_tokens_full(doc));
    for (needle, off) in [
        ("fn db(", 3),
        ("test: int, using", 0),
        ("using: int, from", 0),
        ("from: int, params", 0),
        ("params: int)", 0),
        ("let seed =", 4),
        ("= db(1", 2),
        ("p.using", 2),
        ("p.params", 2),
    ] {
        let p = pos_of(src, needle, off);
        assert!(
            !toks.iter().any(|&(l, s, _, tt, _)| l == p.line && s == p.character && tt == kw_tt),
            "`{needle}` should NOT be highlighted as keyword outside suite"
        );
    }

    // Hover, goto-def, references, rename, and inlay hints all work on contextual keyword names.
    assert!(hover_text(features::hover(doc, pos_of(src, "= db(1", 2))).contains("fn db("));
    assert_eq!(
        goto_scalar(features::goto_definition(doc, pos_of(src, "= db(1", 2))).range,
        range_of(src, "db(")
            .start
            .let_with_len(2)
    );
    let db_refs = features::references(&state, doc, pos_of(src, "fn db(", 3), true).unwrap();
    assert_eq!(db_refs.len(), 2, "{db_refs:?}");

    // Renaming a local to contextual keywords `using` / `params` / `db` is accepted.
    assert!(features::rename(&state, doc, pos_of(src, "let seed =", 4), "using").is_ok());
    assert!(features::rename(&state, doc, pos_of(src, "let seed =", 4), "params").is_ok());
    assert!(features::rename(&state, doc, pos_of(src, "let seed =", 4), "db").is_ok());

    let hints = hint_labels(features::inlay_hints(doc, FULL_RANGE));
    assert!(hints.iter().any(|h| h == " -> int"), "{hints:?}");
    assert!(hints.iter().any(|h| h == ": Params"), "{hints:?}");
}

trait PosExt {
    fn let_with_len(self, len: u32) -> Range;
}
impl PosExt for Position {
    fn let_with_len(self, len: u32) -> Range {
        Range::new(self, Position::new(self.line, self.character + len))
    }
}

// ============================================================================
// `InfType::Materialized` hover, dot-completion, and inlay hints
// ============================================================================

#[test]
fn materialized_struct_and_enum_hover_completion_and_display() {
    let (proj, _) = setup_sqlite_project(
        "mat_direct",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
struct Report {
    rows: rel { id: int },
    latest: First<{ id: int }>,
    count: int,
}

enum Outcome {
    Found { rows: rel { id: int } },
    Empty,
}

fn holder() {
    let r = 0;
    let e = 0;
    let _x = r. ;
    let _y = e. ;
    r;
    e;
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(uri.clone(), 1, src.to_string());

    let r_span = Span::new(byte_of(src, "let r =", 4), byte_of(src, "let r =", 5));
    let e_span = Span::new(byte_of(src, "let e =", 4), byte_of(src, "let e =", 5));
    let r_dot = Span::new(byte_of(src, "r. ;", 2), byte_of(src, "r. ;", 2));
    let e_dot = Span::new(byte_of(src, "e. ;", 2), byte_of(src, "e. ;", 2));

    let mat_struct = InfType::materialized(InfType::Struct {
        id: StructId(0),
        name: "Report".to_string(),
        args: vec![],
    });
    let mat_enum = InfType::materialized(InfType::Enum {
        id: EnumId(0),
        name: "Outcome".to_string(),
        args: vec![],
    });

    {
        let doc = state.documents.get_mut(&uri).unwrap();
        doc.analysis.semantics.expr_types.insert(r_span, mat_struct.clone());
        doc.analysis.semantics.expr_types.insert(e_span, mat_enum.clone());
        doc.analysis.semantics.dot_completions.retain(|d| d.cursor != r_dot && d.cursor != e_dot);
        doc.analysis.semantics.dot_completions.push(DotCompletion {
            cursor: r_dot,
            receiver_type: mat_struct,
            in_query_expr: false,
        });
        doc.analysis.semantics.dot_completions.push(DotCompletion {
            cursor: e_dot,
            receiver_type: mat_enum,
            in_query_expr: false,
        });
    }

    let doc = state.get(&uri).unwrap();
    assert!(hover_text(features::hover(doc, pos_of(src, "let r =", 4))).contains("materialized Report"));
    assert!(hover_text(features::hover(doc, pos_of(src, "let e =", 4))).contains("materialized Outcome"));

    let r_labels = completion_labels(features::completion(doc, pos_of(src, "r. ;", 2)));
    assert_eq!(r_labels, vec!["rows", "latest", "count"]);

    // Materialized enums have no dot-fields.
    let e_labels = completion_labels(features::completion(doc, pos_of(src, "e. ;", 2)));
    assert!(e_labels.is_empty(), "{e_labels:?}");

    // Inlay hints inside a regular `fn` render `materialized Report` / `materialized Outcome`.
    let hints = hint_labels(features::inlay_hints(doc, FULL_RANGE));
    assert!(hints.iter().any(|h| h == ": materialized Report"), "{hints:?}");
    assert!(hints.iter().any(|h| h == ": materialized Outcome"), "{hints:?}");
}

// ============================================================================
// Dialect-specific capabilities & custom DDL types (PG vs MySQL vs MariaDB vs SQLite)
// ============================================================================

#[test]
fn dialect_capabilities_and_custom_ddl_types_across_pg_mysql_mariadb_sqlite() {
    // PostgreSQL: custom ENUM, uuid, jsonb, inet, timestamptz, serial, GENERATED ALWAYS, all capabilities.
    let pg_proj = TempProject::new("dialect_pg");
    pg_proj.write(
        "rpcql.toml",
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let pg_schema = "\
CREATE TYPE public.user_role AS ENUM ('admin', 'member');
CREATE TABLE accounts (
    id serial PRIMARY KEY,
    ext_id uuid NOT NULL,
    role public.user_role NOT NULL DEFAULT 'member',
    meta jsonb,
    ip inet,
    created_at timestamptz NOT NULL DEFAULT now(),
    tag text GENERATED ALWAYS AS (role::text) STORED
);
CREATE TABLE notes (
    id serial PRIMARY KEY,
    account_id integer NOT NULL,
    body text NOT NULL
);
ALTER TABLE notes ADD COLUMN pinned boolean NOT NULL DEFAULT false;
";
    let pg_schema_uri = path_to_uri(&pg_proj.write("schema.sql", pg_schema)).unwrap();
    let pg_src = "\
query pg_all() {
    let _joined = schema::accounts.outer_join(
        schema::notes,
        \\(a, n) -> a.id == n.account_id,
        \\(a, n) -> { role: a.role, pinned: n.pinned }
    );
    let _win = schema::accounts.window(
        sort(:id asc),
        rows(..=@),
        \\a -> { id: a.id, rn: row_number(), lo: ilike(a.role, \"a%\"), u: gen_random_uuid() }
    );
    schema::accounts.map(\\a -> { id: a.id }).lock_for_share(nowait)
}

modify pg_upsert(ext_id: uuid, role: text) {
    schema::accounts
        .insert({ ext_id: ext_id, role: role })
        .on_conflict(:ext_id, \\(ex, inc) -> ex { role: inc.role })
        .returning(\\a -> { id: a.id, tag: a.tag })
}
";
    let pg_uri = path_to_uri(&pg_proj.write("rpcql/queries.rpcql", pg_src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(pg_uri.clone(), 1, pg_src.to_string());
    assert!(diags_for_uri(&u, &pg_uri).is_empty(), "PG diags: {u:?}");

    let pg_doc = state.get(&pg_uri).unwrap();
    assert_eq!(
        pg_doc.catalog.get("accounts").unwrap().custom_types.get("role").map(String::as_str),
        Some("user_role")
    );
    let hv = hover_text(features::hover(pg_doc, pos_of(pg_src, "schema::accounts", 9)));
    assert!(hv.contains("ext_id: uuid"), "{hv}");
    assert!(hv.contains("role: text"), "{hv}");
    assert!(hv.contains("meta: Maybe<jsonb>"), "{hv}");
    assert!(hv.contains("/* DEFAULT */"), "{hv}");
    assert!(hv.contains("/* GENERATED */"), "{hv}");

    let notes_hv = hover_text(features::hover(pg_doc, pos_of(pg_src, "schema::notes", 9)));
    assert!(notes_hv.contains("pinned: bool"), "{notes_hv}");

    // Goto-definition on `accounts` finds `CREATE TABLE accounts` after `CREATE TYPE`.
    let loc = goto_scalar(features::goto_definition(pg_doc, pos_of(pg_src, "schema::accounts", 9)));
    assert_eq!(loc.uri, pg_schema_uri);
    assert_eq!(loc.range.start.line, 1);

    let pg_gen = completion_labels(features::completion(pg_doc, Position::new(0, 0)));
    assert!(pg_gen.contains(&"uuid".to_string()));
    assert!(pg_gen.contains(&"jsonb".to_string()));
    assert!(pg_gen.contains(&"gen_random_uuid".to_string()));

    // MySQL vs MariaDB: ENUM, AUTO_INCREMENT, returning/outer_join/targeted on_conflict/framed ranking windows rejected;
    // `lock_for_share(nowait)` accepted on MySQL and rejected on MariaDB.
    let mysql_schema = "\
CREATE TABLE `items` (
    `id` INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    `status` ENUM('open', 'closed') NOT NULL,
    `payload` JSON,
    `ts` DATETIME NOT NULL
);
";
    let cap_probe = "\
query q_lock_share() {
    schema::items.map(\\i -> { id: i.id }).lock_for_share(nowait)
}
query q_lock_bare() {
    schema::items.map(\\i -> { id: i.id }).lock_for_share()
}
query q_outer() {
    schema::items.outer_join(schema::items, \\(a, b) -> a.id == b.id, \\(a, b) -> { id: a.id })
}
query q_win() {
    schema::items.window(sort(:id asc), rows(..=@), \\i -> { id: i.id, rn: row_number() })
}
modify m_ret(s: text, ts: datetime) {
    schema::items.insert({ status: s, ts: ts }).on_conflict(:id).returning(\\i -> { id: i.id })
}
";
    for (dialect, expect_share_mod_err) in [("mysql", false), ("mariadb", true)] {
        let p = TempProject::new(dialect);
        p.write(
            "rpcql.toml",
            &format!("dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n"),
        );
        p.write("schema.sql", mysql_schema);
        let uri = path_to_uri(&p.write("rpcql/queries.rpcql", cap_probe)).unwrap();
        let u = state.open_doc(uri.clone(), 1, cap_probe.to_string());
        let ds = diags_for_uri(&u, &uri);
        let msgs: Vec<&str> = ds.iter().map(|d| d.message.as_str()).collect();
        assert!(msgs.iter().any(|m| m.contains("outer_join") || m.contains("OUTER")), "{dialect}: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("returning") || m.contains("RETURNING")), "{dialect}: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("on_conflict") || m.contains("conflict")), "{dialect}: {msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("frame") || m.contains("ranking")), "{dialect}: {msgs:?}");
        let has_share_mod = msgs.iter().any(|m| m.contains("lock_for_share") || m.contains("nowait"));
        assert_eq!(has_share_mod, expect_share_mod_err, "{dialect}: {msgs:?}");
    }

    // SQLite: rejects row locking, accepts returning/outer_join/framed windows/targeted on_conflict.
    let (sq_proj, _) = setup_sqlite_project(
        "dialect_sq",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, val REAL NOT NULL, raw BLOB);\n",
    );
    let sq_src = "\
query q_lock() { schema::items.map(\\i -> { id: i.id }).lock_for_update() }
query q_ok() {
    let _o = schema::items.outer_join(schema::items, \\(a, b) -> a.id == b.id, \\(a, b) -> { id: a.id });
    schema::items.window(sort(:id asc), rows(..=@), \\i -> { id: i.id, rn: row_number() })
}
modify m_ok(v: real) {
    schema::items.insert({ val: v }).on_conflict(:id).returning(\\i -> { id: i.id })
}
";
    let sq_uri = path_to_uri(&sq_proj.write("rpcql/queries.rpcql", sq_src)).unwrap();
    let u = state.open_doc(sq_uri.clone(), 1, sq_src.to_string());
    let ds = diags_for_uri(&u, &sq_uri);
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert!(ds[0].message.contains("lock"), "{ds:?}");
    let sq_gen = completion_labels(features::completion(state.get(&sq_uri).unwrap(), Position::new(0, 0)));
    assert!(sq_gen.contains(&"real".to_string()));
    assert!(!sq_gen.contains(&"uuid".to_string()));

    // Switching dialect in `rpcql.toml` + `on_watched_files_changed` updates completions and diagnostics.
    let cfg_uri = path_to_uri(&sq_proj.write(
        "rpcql.toml",
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    ))
    .unwrap();
    state.on_watched_files_changed(&[cfg_uri]);
    let reloaded = state.get(&sq_uri).unwrap();
    assert_eq!(reloaded.dialect.as_dialect().name(), "postgres");
    let rel_gen = completion_labels(features::completion(reloaded, Position::new(0, 0)));
    assert!(rel_gen.contains(&"uuid".to_string()));
    assert!(!rel_gen.contains(&"real".to_string()));
}

// ============================================================================
// Error-recovered / partial ASTs across every LSP handler (no panics)
// ============================================================================

#[test]
fn error_recovered_partial_asts_never_panic_across_all_handlers() {
    let (proj, _) = setup_sqlite_project(
        "partial_ast",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    // Intentionally broken imported sibling.
    proj.write("rpcql/broken.rpcql", "struct S { a: \nfn bad(x: int { x +\n");

    let snippets: &[&str] = &[
        "",
        "   \r\n\t\r\n",
        "import",
        "import schema::",
        "import schema::.",
        "import schema::* as x;",
        "import broken::",
        "import a::b::;",
        "import a::b as ;",
        "struct",
        "struct S<",
        "struct S { a: , b: int",
        "enum E {",
        "enum E { A(, B { x: ",
        "type T =",
        "type T<A,> = rel {",
        "fn",
        "fn f(",
        "fn f(x:",
        "fn f(x: int, ) ->",
        "fn f() -> rel {",
        "fn f() -> { -x } {",
        "fn f() {",
        "fn f() { let",
        "fn f() { let (a, b",
        "fn f() { let x = ",
        "fn f() { let x = 1 else {",
        "fn f() { var = 1; }",
        "fn f() { & }",
        "fn f() { * }",
        "fn f() { return ; break; continue; }",
        "fn f() { if let = 1 { } else if { } }",
        "fn f() { match { _ => , } }",
        "fn f() { while { } for in { } }",
        "fn f() { fn(x) -> }",
        "fn f() { \\r -> }",
        "fn f() { (1 : ) }",
        "fn f() { cast(1, ) }",
        "fn f() { typeof( }",
        "query q() { schema:: }",
        "query q() { schema::users. }",
        "query q() { schema::users.filter( }",
        "query q() { schema::users.filter(\\u -> u. ) }",
        "query q() { schema::users.filter(\\u -> u..id) }",
        "query q() { schema::users.map(\\u -> { u. }) }",
        "query q() { schema::users.map(\\u -> u { - , a => , b: }) }",
        "query q() { schema::users.group_by(:, \\u -> { }) }",
        "query q() { schema::users.window(partition(:, sort(: asc), rows(..=), \\u -> { }) }",
        "query q() { schema::users.sort(: desc unknowns_first, ) }",
        "query q() { schema::users.left_join(schema::users, \\(a, b) -> a. , \\(a, b) -> { }) }",
        "modify m() { schema::users.insert({ id: }) }",
        "modify m() { schema::users.insert([).on_conflict(:, ).returning(\\u -> { }) }",
        "modify m() { schema::users.update(\\u -> u { name: }). }",
        "modify m() { schema::users.delete(). }",
        "suite",
        "suite s {",
        "suite s { import a::; db d from { users { { id: } } } test t(x: int { seed users { { } }; } params { \"a\": } }",
        "fn f() { let s = \"unterminated\r\nfn g() -> int { 1 }",
        "fn f() { /* unterminated 🎉 comment",
        "fn f() { let s = \"\\u{ZZZZ}\"; let t = \"\\q\"; }",
        "fn f() {\r\n    let s = \"🎉é中\";\r\n    broken::S { a: 1 }.\r\n}\r\n",
        "fn f() { let x = 1; x.0.1. }",
        "fn f() { let x = broken::missing(1, 2, ; }",
        "fn f() { 1 + * / - ! ?? && || == != <= >= .. ..= => -> :: : ; , }",
        // Lexer errors and truncated headers.
        "\"unterminated",
        "fn f() { \"\\u{D800}\" }",
        "fn f() { \"\\u{110000}\" }",
        "fn f() { \"\\u{123\" }",
        "fn f() { 1e }",
        "fn f() { 99999999999999999999999999999 }",
        "fn f() { § }",
        "fn f() { 😀 }",
        "fn f() { \0 }",
        "fn f",
        "fn f() ->",
        "query q",
        "modify m",
        "struct S {",
        "suite s;",
        "suite s { db d from {} test t( }",
        "fn f() { users. }",
        "fn f() { ( }",
        "fn f() { ) }",
        "fn f() { cast( }",
    ];

    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", "")).unwrap();
    let mut state = WorldState::new();

    for (idx, &src) in snippets.iter().enumerate() {
        state.update_doc(&uri, (idx + 1) as i32, src.to_string());
        let doc = state.get(&uri).unwrap();

        // Whole-document handlers.
        let toks = decode_semantic_tokens(features::semantic_tokens_full(doc));
        for pair in toks.windows(2) {
            assert!(
                (pair[0].0, pair[0].1) <= (pair[1].0, pair[1].1),
                "non-monotonic semantic tokens in snippet {idx}: {pair:?}"
            );
        }
        let DocumentSymbolResponse::Nested(syms) = features::document_symbols(doc) else {
            panic!("expected nested symbols");
        };
        check_symbol_ranges_nested(&syms);
        let _ = features::folding_ranges(doc);
        let _ = features::inlay_hints(doc, FULL_RANGE);
        let _ = diagnostics_for(doc);

        // Position-based handlers across start, mid, end of each line plus past-EOF.
        let mut positions = vec![
            Position::new(0, 0),
            Position::new(999, 999),
        ];
        for (line_no, line_text) in src.split('\n').enumerate() {
            let trimmed = line_text.strip_suffix('\r').unwrap_or(line_text);
            let utf16_len: u32 = trimmed.chars().map(char::len_utf16).sum::<usize>() as u32;
            positions.push(Position::new(line_no as u32, 0));
            positions.push(Position::new(line_no as u32, utf16_len / 2));
            positions.push(Position::new(line_no as u32, utf16_len));
            positions.push(Position::new(line_no as u32, utf16_len + 5));
        }

        for pos in positions {
            let _ = features::hover(doc, pos);
            let _ = features::goto_definition(doc, pos);
            let _ = features::references(&state, doc, pos, true);
            let _ = features::document_highlight(doc, pos);
            let _ = features::prepare_rename(doc, pos);
            let _ = features::rename(&state, doc, pos, "renamed_ident");
            let _ = features::completion(doc, pos);
            let _ = features::signature_help(doc, pos);
        }
    }
}

// ============================================================================
// Ignored `BUG:` regression tests (every test verified failing)
// ============================================================================

#[test]
fn bug_non_root_module_analysis_diagnostics_dropped() {
    let (proj, _) = setup_sqlite_project(
        "bug_non_root_analysis",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let sub_src = "\
query unproj() {
    schema::users
}
modify wipe() {
    schema::users.delete()
}
";
    proj.write("rpcql/queries.rpcql", "import sub;\n");
    let sub_uri = path_to_uri(&proj.write("rpcql/sub.rpcql", sub_src)).unwrap();

    let mut state = WorldState::new();
    let updates = state.open_doc(sub_uri.clone(), 1, sub_src.to_string());
    let ds = diags_for_uri(&updates, &sub_uri);
    assert!(
        ds.iter().any(|d| d.message.contains("explicitly project")),
        "expected unprojected-query diagnostic in non-entry `sub.rpcql`, got {ds:?}"
    );
    assert!(
        ds.iter().any(|d| d.message.contains("delete")),
        "expected unfiltered-delete diagnostic in non-entry `sub.rpcql`, got {ds:?}"
    );
}

#[test]
fn bug_circular_import_diagnostic_dropped_in_both_files() {
    let (proj, _) = setup_sqlite_project("bug_cycle_both", "");
    let a_src = "import b;\nfn fa() -> int { 1 }\n";
    let b_src = "import a;\nfn fb() -> int { 2 }\n";
    let a_uri = path_to_uri(&proj.write("rpcql/a.rpcql", a_src)).unwrap();
    let b_uri = path_to_uri(&proj.write("rpcql/b.rpcql", b_src)).unwrap();

    let mut state = WorldState::new();
    let ua = state.open_doc(a_uri.clone(), 1, a_src.to_string());
    let ub = state.open_doc(b_uri.clone(), 1, b_src.to_string());
    let da = diags_for_uri(&ua, &a_uri);
    let db = diags_for_uri(&ub, &b_uri);
    assert!(
        da.iter().any(|d| d.message.contains("circular"))
            || db.iter().any(|d| d.message.contains("circular")),
        "expected circular-import diagnostic in at least one file of cycle, got a={da:?}, b={db:?}"
    );
}

#[test]
fn bug_entry_file_analysis_skipped_when_imported_module_has_error() {
    let (proj, _) = setup_sqlite_project(
        "bug_analysis_skipped",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    proj.write(
        "rpcql/helper.rpcql",
        "fn unrelated_broken() -> int { \"not an int\" }\n",
    );
    let q_src = "\
import helper;
query unproj() {
    schema::users
}
";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    let updates = state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let ds = diags_for_uri(&updates, &q_uri);
    assert!(
        ds.iter().any(|d| d.message.contains("explicitly project")),
        "expected unprojected-query diagnostic even when imported `helper.rpcql` has an unrelated error, got {ds:?}"
    );
}

#[test]
fn bug_entry_file_symbols_mismatch_when_imported_by_name() {
    let (proj, _) = setup_sqlite_project("bug_entry_mod_path", "");
    let entry_src = "struct EntryItem { id: int }\nfn make_item() -> EntryItem { EntryItem { id: 1 } }\n";
    let sub_src = "import queries::EntryItem;\nimport queries::make_item;\nfn use_it() -> EntryItem { make_item() }\n";
    let entry_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", entry_src)).unwrap();
    let sub_uri = path_to_uri(&proj.write("rpcql/consumer.rpcql", sub_src)).unwrap();

    let mut state = WorldState::new();
    let u1 = state.open_doc(entry_uri.clone(), 1, entry_src.to_string());
    let u2 = state.open_doc(sub_uri.clone(), 1, sub_src.to_string());
    assert!(diags_for_uri(&u1, &entry_uri).is_empty(), "{u1:?}");
    assert!(diags_for_uri(&u2, &sub_uri).is_empty(), "{u2:?}");

    let edoc = state.get(&entry_uri).unwrap();
    let refs = features::references(&state, edoc, pos_of(entry_src, "struct EntryItem", 8), true).unwrap();
    assert!(
        refs.iter().any(|l| l.uri == sub_uri),
        "expected references to `EntryItem` to include `consumer.rpcql`, got {refs:?}"
    );
}

#[test]
fn bug_aliased_function_import_misses_call_in_references() {
    let (proj, _) = setup_sqlite_project("bug_fn_alias_refs", "");
    let common_src = "fn bump(x: int) -> int { x + 1 }\n";
    let q_src = "import common::bump as inc;\nfn main_fn() -> int { inc(1) }\n";
    let common_uri = path_to_uri(&proj.write("rpcql/common.rpcql", common_src)).unwrap();
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    state.open_doc(common_uri.clone(), 1, common_src.to_string());
    state.open_doc(q_uri.clone(), 1, q_src.to_string());

    let cdoc = state.get(&common_uri).unwrap();
    let refs = features::references(&state, cdoc, pos_of(common_src, "fn bump", 4), true).unwrap();
    let q_refs: Vec<&Location> = refs.iter().filter(|l| l.uri == q_uri).collect();
    assert_eq!(
        q_refs.len(),
        2,
        "expected both `import common::bump` and `inc(1)` call site in references, got {q_refs:?}"
    );
}

#[test]
fn bug_aliased_function_import_rename_desyncs_call_site() {
    let (proj, _) = setup_sqlite_project("bug_fn_alias_ren", "");
    let common_src = "fn bump(x: int) -> int { x + 1 }\n";
    let q_src = "import common::bump as inc;\nfn main_fn() -> int { inc(1) }\n";
    proj.write("rpcql/common.rpcql", common_src);
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    state.open_doc(q_uri.clone(), 1, q_src.to_string());

    let qdoc = state.get(&q_uri).unwrap();
    let inc_pos = pos_of(q_src, "inc(1)", 1);
    assert!(
        features::prepare_rename(qdoc, inc_pos).is_none()
            && features::rename(&state, qdoc, inc_pos, "add_one").is_err(),
        "renaming through function import alias `inc(1)` should be rejected instead of desyncing `as inc`"
    );
}

#[test]
fn bug_import_symbol_alias_span_has_no_goto_def_or_hover() {
    let (proj, _) = setup_sqlite_project("bug_sym_alias_span", "");
    let common_src = "struct Foo { x: int }\nfn bar() -> int { 1 }\n";
    let q_src = "import common::Foo as LocalFoo;\nimport common::bar as local_bar;\nfn f() -> LocalFoo { LocalFoo { x: local_bar() } }\n";
    let common_uri = path_to_uri(&proj.write("rpcql/common.rpcql", common_src)).unwrap();
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let qdoc = state.get(&q_uri).unwrap();

    let alias_pos = pos_of(q_src, "as LocalFoo;", 4);
    let def = features::goto_definition(qdoc, alias_pos);
    assert!(
        matches!(def, Some(GotoDefinitionResponse::Scalar(ref loc)) if loc.uri == common_uri),
        "expected goto_definition on `LocalFoo` in import alias clause to jump to `common.rpcql`, got {def:?}"
    );
}

#[test]
fn bug_rename_does_not_expand_shorthand_in_params_insert_or_addrof() {
    let (proj, _) = setup_sqlite_project(
        "bug_shorthand_rename",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
struct Row {
    name: text,
}

fn take(Row { name }: Row) -> text {
    let _p = &Row { name };
    name
}

modify bulk(name: text) {
    schema::items.insert([Row { name }])
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();

    let edit = features::rename(&state, doc, pos_of(src, "name: text,", 1), "label")
        .unwrap()
        .unwrap()
        .changes
        .unwrap()
        .remove(&uri)
        .unwrap();
    let expanded_count = edit.iter().filter(|e| e.new_text == "label: name").count();
    assert_eq!(
        expanded_count, 3,
        "expected all 3 shorthands (param pattern, `&Row {{ name }}`, `insert([Row {{ name }}])`) to expand to `label: name`, got {edit:?}"
    );
}

#[test]
fn bug_document_highlight_misses_struct_shorthand_field() {
    let (proj, _) = setup_sqlite_project("bug_hl_shorthand", "");
    let src = "\
struct Filter {
    min_id: int,
}
fn make(min_id: int) -> int {
    let f = Filter { min_id };
    f.min_id
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();

    let hl = features::document_highlight(doc, pos_of(src, "f.min_id", 3)).unwrap();
    assert_eq!(
        hl.len(),
        3,
        "expected def + shorthand + field access (3 highlights), got {hl:?}"
    );
    assert!(hl.iter().any(|h| h.kind == Some(DocumentHighlightKind::WRITE)));
}

#[test]
fn bug_watched_file_change_ignores_closed_rpcql_module() {
    let (proj, _) = setup_sqlite_project("bug_watch_rpcql", "");
    let lib_path = proj.write("rpcql/lib.rpcql", "fn num() -> int { 1 }\n");
    let lib_uri = path_to_uri(&lib_path).unwrap();
    let q_src = "fn main_fn() -> int { lib::num() }\n";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    let u = state.open_doc(q_uri.clone(), 1, q_src.to_string());
    assert!(diags_for_uri(&u, &q_uri).is_empty(), "{u:?}");

    // External edit to closed `lib.rpcql` on disk followed by watched-file notification.
    proj.write("rpcql/lib.rpcql", "fn num() -> text { \"oops\" }\n");
    let watched = state.on_watched_files_changed(&[lib_uri]);
    assert!(
        !diags_for_uri(&watched, &q_uri).is_empty(),
        "expected open `queries.rpcql` to be reanalyzed when closed `lib.rpcql` changes on disk, got {watched:?}"
    );
}

#[test]
fn bug_schema_json_not_supported_in_lsp() {
    let proj = TempProject::new("bug_schema_json");
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.json\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let schema_json = format!(
        r#"{{
  "format_version": {},
  "tables": {{
    "users": {{
      "name": "users",
      "columns": {{
        "id": {{ "Scalar": "int" }}
      }}
    }}
  }}
}}"#,
        rpcql_core::FORMAT_VERSION
    );
    assert!(
        rpcql_core::load_catalog_from_json(&schema_json).is_ok(),
        "test fixture must be a valid canonical schema.json"
    );
    proj.write("schema.json", &schema_json);
    let q_src = "query q() { schema::users.map(\\u -> { id: u.id }) }\n";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    let u = state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let ds = diags_for_uri(&u, &q_uri);
    assert!(ds.is_empty(), "expected valid `schema.json` to load cleanly in LSP, got {ds:?}");
}

#[test]
fn bug_general_completion_omits_imported_symbols_and_aliases() {
    let (proj, _) = setup_sqlite_project("bug_gen_comp_imports", "");
    proj.write("rpcql/common.rpcql", "struct Filter { id: int }\nfn helper() -> int { 1 }\n");
    let q_src = "import common::Filter;\nimport common::helper as h;\nfn f() {\n    \n}\n";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();

    let mut state = WorldState::new();
    state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        Position::new(3, 4),
    ));
    assert!(labels.contains(&"Filter".to_string()), "{labels:?}");
    assert!(labels.contains(&"h".to_string()), "{labels:?}");
}

#[test]
fn bug_double_colon_completion_on_qualified_enum_uses_local_shadow() {
    let (proj, _) = setup_sqlite_project("bug_enum_shadow", "");
    proj.write("rpcql/other.rpcql", "enum SortDir { RemoteOnly }\n");
    let q_src = "\
import other;
enum SortDir { LocalOnly }
fn f() {
    let _ = other::SortDir::
}
";
    let q_uri = path_to_uri(&proj.write("rpcql/queries.rpcql", q_src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(q_uri.clone(), 1, q_src.to_string());
    let labels = completion_labels(features::completion(
        state.get(&q_uri).unwrap(),
        pos_of(q_src, "other::SortDir::", 16),
    ));
    assert!(
        labels.contains(&"RemoteOnly".to_string()) && !labels.contains(&"LocalOnly".to_string()),
        "expected `RemoteOnly` (not local shadow `LocalOnly`), got {labels:?}"
    );
}

#[test]
fn bug_dot_completion_ignores_dialect_capabilities() {
    let (sq_proj, _) = setup_sqlite_project(
        "bug_cap_comp_sq",
        "CREATE TABLE items (id INTEGER PRIMARY KEY);\n",
    );
    let sq_src = "query q() { schema::items. }\n";
    let sq_uri = path_to_uri(&sq_proj.write("rpcql/queries.rpcql", sq_src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(sq_uri.clone(), 1, sq_src.to_string());
    let sq_labels = completion_labels(features::completion(
        state.get(&sq_uri).unwrap(),
        pos_of(sq_src, "schema::items.", 14),
    ));
    assert!(
        !sq_labels.contains(&"lock_for_update".to_string())
            && !sq_labels.contains(&"lock_for_share".to_string()),
        "SQLite dot-completion should omit unsupported row-locking ops, got {sq_labels:?}"
    );

    let my_proj = TempProject::new("bug_cap_comp_my");
    my_proj.write(
        "rpcql.toml",
        "dialect = \"mysql\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    my_proj.write("schema.sql", "CREATE TABLE items (id INT PRIMARY KEY);\n");
    let my_src = "modify m() { schema::items.insert({ id: 1 }). }\n";
    let my_uri = path_to_uri(&my_proj.write("rpcql/queries.rpcql", my_src)).unwrap();
    state.open_doc(my_uri.clone(), 1, my_src.to_string());
    let my_labels = completion_labels(features::completion(
        state.get(&my_uri).unwrap(),
        pos_of(my_src, "). ", 2),
    ));
    assert!(
        !my_labels.contains(&"returning".to_string()),
        "MySQL mod dot-completion should omit unsupported `returning`, got {my_labels:?}"
    );
}

#[test]
fn bug_rel_ops_and_builtins_missing_cross_join_append_concat() {
    let (proj, _) = setup_sqlite_project(
        "bug_missing_ops",
        "CREATE TABLE a (id INTEGER PRIMARY KEY);\nCREATE TABLE b (bid INTEGER PRIMARY KEY);\n",
    );
    let src = "\
query q() {
    let _c = schema::a.cross_join(schema::b);
    let _d = schema::a. ;
    let xs = append([1], 2);
    let _ys = concat(xs, [3]);
    schema::a.map(\\r -> { id: r.id })
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(uri.clone(), 1, src.to_string());
    let doc = state.get(&uri).unwrap();

    let rel_labels = completion_labels(features::completion(doc, pos_of(src, "schema::a. ;", 10)));
    assert!(rel_labels.contains(&"cross_join".to_string()), "{rel_labels:?}");
    assert!(features::signature_help(doc, pos_of(src, "cross_join(", 11)).is_some());
    assert!(features::signature_help(doc, pos_of(src, "append(", 7)).is_some());
    assert!(features::signature_help(doc, pos_of(src, "concat(", 7)).is_some());
}

#[test]
fn bug_block_level_table_import_invisible_to_goto_def_and_completion() {
    let (proj, schema_uri) = setup_sqlite_project(
        "bug_block_import",
        "CREATE TABLE users (\n    id INTEGER PRIMARY KEY,\n    bio TEXT NOT NULL\n);\n",
    );
    let src = "\
query q() {
    import schema::users;
    users.map(\\u -> { bio: u.bio })
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();

    let col_def = features::goto_definition(doc, pos_of(src, "u.bio", 3));
    assert!(
        matches!(col_def, Some(GotoDefinitionResponse::Scalar(ref loc)) if loc.uri == schema_uri && loc.range.start.line == 2),
        "expected goto_definition on `u.bio` from block-level `import schema::users;`, got {col_def:?}"
    );
}

#[test]
fn bug_unterminated_string_crlf_diagnostic_span_crosses_newline() {
    let (proj, _) = setup_sqlite_project("bug_unterm_str_crlf", "");
    let src = "fn f() {\r\n    let s = \"abc🎉\r\n}\r\n";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    let ds = diags_for_uri(&u, &uri);
    let err = ds
        .iter()
        .find(|d| d.message.contains("unterminated string"))
        .unwrap_or_else(|| panic!("expected unterminated string error, got {ds:?}"));
    assert_eq!(
        err.range.end.line, 1,
        "diagnostic span should end on line 1 before CRLF, got {:?}",
        err.range
    );
}

#[test]
fn bug_inlay_hints_skips_suite_items() {
    let (proj, _) = setup_sqlite_project(
        "bug_hints_suite",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
struct Report { rows: rel { id: int } }
suite s {
    test t() {
        let rep = 0;
        rep;
    }
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(uri.clone(), 1, src.to_string());

    let rep_span = Span::new(byte_of(src, "let rep =", 4), byte_of(src, "let rep =", 7));
    {
        let doc = state.documents.get_mut(&uri).unwrap();
        doc.analysis.semantics.expr_types.insert(
            rep_span,
            InfType::materialized(InfType::Struct {
                id: StructId(0),
                name: "Report".to_string(),
                args: vec![],
            }),
        );
    }

    let hints = hint_labels(features::inlay_hints(state.get(&uri).unwrap(), FULL_RANGE));
    assert!(
        hints.iter().any(|h| h.contains("Report")),
        "expected inlay hint for `rep` inside `suite` `test`, got {hints:?}"
    );
}

#[test]
fn bug_dot_completion_materialized_struct_shows_unmaterialized_field_types() {
    let (proj, _) = setup_sqlite_project("bug_mat_detail", "");
    let src = "\
struct Report {
    rows: rel { id: int },
    latest: First<{ id: int }>,
}
fn f() {
    let r = 0;
    let _x = r. ;
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(uri.clone(), 1, src.to_string());

    let r_dot = Span::new(byte_of(src, "r. ;", 2), byte_of(src, "r. ;", 2));
    {
        let doc = state.documents.get_mut(&uri).unwrap();
        doc.analysis.semantics.dot_completions.retain(|d| d.cursor != r_dot);
        doc.analysis.semantics.dot_completions.push(DotCompletion {
            cursor: r_dot,
            receiver_type: InfType::materialized(InfType::Struct {
                id: StructId(0),
                name: "Report".to_string(),
                args: vec![],
            }),
            in_query_expr: false,
        });
    }

    let items = completion_items(features::completion(
        state.get(&uri).unwrap(),
        pos_of(src, "r. ;", 2),
    ));
    let rows_detail = items.iter().find(|i| i.label == "rows").unwrap().detail.as_deref().unwrap_or("");
    let latest_detail = items.iter().find(|i| i.label == "latest").unwrap().detail.as_deref().unwrap_or("");
    assert!(
        rows_detail.starts_with("List<") && latest_detail.starts_with("Maybe<"),
        "expected materialized `List<...>` / `Maybe<...>` field details, got rows=`{rows_detail}`, latest=`{latest_detail}`"
    );
}

#[test]
fn bug_inlay_hints_tuple_let_for_if_let_and_insert_rel() {
    let (proj, _) = setup_sqlite_project(
        "bug_hints_more",
        "CREATE TABLE items (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
fn f(xs: List<int>, maybe_n: Maybe<int>) -> int {
    let (a, b) = (1, \"hi\");
    for elem in xs {
        let _ = elem;
    }
    if let unwrapped = maybe_n {
        let _ = unwrapped;
    }
    a + 0
}
modify m() {
    schema::items.insert(schema::items.map(\\row -> { id: row.id }))
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");

    let hints = features::inlay_hints(state.get(&uri).unwrap(), FULL_RANGE);
    let has_hint_after = |needle: &str| {
        let end = range_of(src, needle).end;
        hints.iter().any(|h| h.position == end)
    };
    assert!(has_hint_after("let (a"), "missing hint on tuple binding `a`: {hints:?}");
    assert!(has_hint_after("for elem"), "missing hint on `for` binding `elem`: {hints:?}");
    assert!(has_hint_after("if let unwrapped"), "missing hint on `if let` binding: {hints:?}");
    assert!(has_hint_after("\\row"), "missing hint on callback inside `insert(rel)`: {hints:?}");
}

#[test]
fn bug_collect_suite_keywords_unclosed_test_params_suppresses_rest() {
    let (proj, _) = setup_sqlite_project(
        "bug_suite_kw_unclosed",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
suite broken_suite {
    test bad(x: int {
        let _ = 1;
    }
    test after_bad() {
        seed users { { id: 1 } };
    }
}
suite next_suite {
    db base { users { { id: 1 } } }
    test ok() using base {}
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    state.open_doc(uri.clone(), 1, src.to_string());
    let toks = decode_semantic_tokens(features::semantic_tokens_full(state.get(&uri).unwrap()));
    let kw_tt = token_type_index("keyword");
    let db_pos = pos_of(src, "db base", 0);
    assert!(
        toks.iter().any(|&(l, s, _, tt, _)| l == db_pos.line && s == db_pos.character && tt == kw_tt),
        "expected `db` in `next_suite` to still be highlighted as keyword after unclosed `(` in earlier test"
    );
}

#[test]
fn bug_suite_using_db_goto_def_and_test_call_references() {
    let (proj, _) = setup_sqlite_project(
        "bug_suite_refs",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let q_src = "query list_users() { schema::users.map(\\u -> { id: u.id }) }\n";
    let t_src = "\
suite s {
    db base_db {
        users { { id: 1 } }
    }
    test checks() using base_db {
        let _ = list_users();
    }
}
";
    proj.write("rpcql/queries.rpcql", q_src);
    let t_uri = path_to_uri(&proj.write("rpcql/suite_test.rpcql", t_src)).unwrap();

    let mut state = WorldState::new();
    state.open_doc(t_uri.clone(), 1, t_src.to_string());
    let tdoc = state.get(&t_uri).unwrap();
    let def = features::goto_definition(tdoc, pos_of(t_src, "using base_db", 7));
    assert!(
        matches!(def, Some(GotoDefinitionResponse::Scalar(ref loc)) if loc.uri == t_uri && loc.range.start.line == 1),
        "expected goto_definition on `using base_db` to jump to `db base_db`, got {def:?}"
    );
}

#[test]
fn bug_alter_table_added_column_goto_def() {
    let (proj, schema_uri) = setup_sqlite_project(
        "bug_alter_col_goto",
        "CREATE TABLE users (\n    id INTEGER PRIMARY KEY\n);\nALTER TABLE users ADD COLUMN bio TEXT NOT NULL DEFAULT '';\n",
    );
    let src = "import schema::users;\nquery q() { users.map(\\u -> { id: u.id, bio: u.bio }) }\n";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();

    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();
    let def = features::goto_definition(doc, pos_of(src, "u.bio", 3));
    assert!(
        matches!(def, Some(GotoDefinitionResponse::Scalar(ref loc)) if loc.uri == schema_uri && loc.range.start.line == 3),
        "expected goto_definition on `u.bio` to jump to ALTER TABLE line 3, got {def:?}"
    );
}

#[test]
fn bug_hover_on_script_record_field_access_missing() {
    let (proj, _) = setup_sqlite_project(
        "bug_script_rec_field",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
fn f(r: { id: int }) -> int {
    r.id
}
";
    let uri = path_to_uri(&proj.write("rpcql/queries.rpcql", src)).unwrap();
    let mut state = WorldState::new();
    let u = state.open_doc(uri.clone(), 1, src.to_string());
    assert!(diags_for_uri(&u, &uri).is_empty(), "{u:?}");
    let doc = state.get(&uri).unwrap();
    let id_pos = pos_of(src, "r.id", 3);
    assert!(
        doc.analysis.semantics.symbol_at(byte_of(src, "r.id", 2)).is_some(),
        "expected semantic symbol recorded for script-phase record field access `r.id`"
    );
    let hv = hover_text(features::hover(doc, id_pos));
    assert!(hv.contains("id"), "expected field name `id` in hover, got `{hv}`");
}

#[test]
fn bug_unclosed_rel_op_signature_help_preserves_mod_receiver() {
    let (proj, _) = setup_sqlite_project(
        "bug_unclosed_rel_op_sig",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let sig_label_doc = |src: &str, needle: &str, off: usize, rel_path: &str| {
        let uri = path_to_uri(&proj.write(rel_path, src)).unwrap();
        let mut state = WorldState::new();
        let updates = state.open_doc(uri.clone(), 1, src.to_string());
        let diags = diags_for_uri(&updates, &uri).to_vec();
        let doc = state.get(&uri).unwrap();
        let sh = features::signature_help(doc, pos_of(src, needle, off))
            .unwrap_or_else(|| panic!("expected signature help for `{needle}` in:\n{src}"));
        let sig = &sh.signatures[0];
        let doc_text = match &sig.documentation {
            Some(lsp_types::Documentation::String(s)) => s.clone(),
            other => panic!("unexpected signature documentation: {other:?}"),
        };
        (sig.label.clone(), doc_text, diags)
    };

    // Unclosed `.first(` on `mod rel S` (projection, identity, partial arg, EOF, `;`, `let`).
    let mod_first_cases = [
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first( }\n",
            ".first(",
            7,
            "rpcql/mf_brace.rpcql",
        ),
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> u).first( }\n",
            ".first(",
            7,
            "rpcql/mf_ident.rpcql",
        ),
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first(1 }\n",
            ".first(",
            7,
            "rpcql/mf_arg.rpcql",
        ),
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first(",
            ".first(",
            7,
            "rpcql/mf_eof.rpcql",
        ),
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first(; }\n",
            ".first(",
            7,
            "rpcql/mf_semi.rpcql",
        ),
        (
            "import schema::users;\nmodify m() {\n    let r = users.insert({ name: \"a\" }).returning(\\u -> { u.id });\n    r.first(\n}\n",
            "r.first(",
            8,
            "rpcql/mf_let_recv.rpcql",
        ),
        (
            "import schema::users;\nmodify m() {\n    let x = users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first(;\n    x\n}\n",
            ".first(",
            7,
            "rpcql/mf_let_init.rpcql",
        ),
    ];
    for (src, needle, off, path) in mod_first_cases {
        let (label, doc_text, diags) = sig_label_doc(src, needle, off, path);
        assert!(label.contains("mod First<S>"), "{path}: label={label}");
        assert!(!doc_text.to_ascii_uppercase().contains("LIMIT"), "{path}: doc={doc_text}");
        assert!(
            diags.iter().any(|d| d.message.contains("expected")),
            "{path}: expected parse diagnostic, got {diags:?}"
        );
        assert!(
            !diags.iter().any(|d| d.message.contains("requires a struct")),
            "{path}: unexpected field-access diagnostic: {diags:?}"
        );
    }

    // Unclosed `.one(` on `mod rel S` in `modify` and helper `fn`.
    for (src, needle, off, path) in [
        (
            "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).one( }\n",
            ".one(",
            5,
            "rpcql/mo_brace.rpcql",
        ),
        (
            "fn helper(r: mod rel { id: int }) { r.one( }\n",
            "r.one(",
            6,
            "rpcql/mo_fn.rpcql",
        ),
    ] {
        let (label, doc_text, diags) = sig_label_doc(src, needle, off, path);
        assert!(label.contains("mod One<S>"), "{path}: label={label}");
        assert!(!doc_text.to_ascii_uppercase().contains("LIMIT"), "{path}: doc={doc_text}");
        assert!(
            diags.iter().any(|d| d.message.contains("expected")),
            "{path}: expected parse diagnostic, got {diags:?}"
        );
    }

    // Contrast: unclosed `q.first(` and `q.one(` keep `rel` signatures mentioning `LIMIT`.
    let qf_src = "import schema::users;\nquery q() { users.map(\\u -> { u.id }).first( }\n";
    let (qf_label, qf_doc, qf_diags) = sig_label_doc(qf_src, ".first(", 7, "rpcql/qf.rpcql");
    assert!(qf_label.contains("First<R>") && !qf_label.contains("mod First"), "{qf_label}");
    assert!(qf_doc.contains("LIMIT 1"), "{qf_doc}");
    assert!(qf_diags.iter().any(|d| d.message.contains("expected")), "{qf_diags:?}");

    let qo_src = "import schema::users;\nquery q() { users.map(\\u -> { u.id }).one( }\n";
    let (qo_label, qo_doc, qo_diags) = sig_label_doc(qo_src, ".one(", 5, "rpcql/qo.rpcql");
    assert!(qo_label.contains("One<R>") && !qo_label.contains("mod One"), "{qo_label}");
    assert!(qo_doc.contains("LIMIT 2"), "{qo_doc}");
    assert!(qo_diags.iter().any(|d| d.message.contains("expected")), "{qo_diags:?}");

    // Contrast: closed `.first()` remains clean with no diagnostics.
    let closed_src = "import schema::users;\nmodify m() { users.insert({ name: \"a\" }).returning(\\u -> { u.id }).first() }\n";
    let (c_label, c_doc, c_diags) = sig_label_doc(closed_src, ".first()", 7, "rpcql/mf_closed.rpcql");
    assert!(c_label.contains("mod First<S>"), "{c_label}");
    assert!(!c_doc.to_ascii_uppercase().contains("LIMIT"), "{c_doc}");
    assert!(c_diags.is_empty(), "{c_diags:?}");
}

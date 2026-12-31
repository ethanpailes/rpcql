use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Exit, Notification as _, PublishDiagnostics,
};
use lsp_types::request::{HoverRequest, Request as _, Shutdown};
use lsp_types::{
    CompletionItem, CompletionResponse, Diagnostic, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentHighlightKind, DocumentSymbol, DocumentSymbolResponse, FoldingRangeKind,
    GotoDefinitionResponse, Hover, HoverContents, HoverParams, InlayHint, InlayHintLabel, Location,
    MarkupContent, OneOf, Position, PublishDiagnosticsParams, Range, SemanticTokensResult,
    SymbolKind, TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
    VersionedTextDocumentIdentifier,
};
use rpcql_compiler::infer::InfType;
use rpcql_compiler::semantics::DotCompletion;
use rpcql_core::{Catalog, LineIndex, Span, StructId};
use rpcql_lsp::features;
use rpcql_lsp::state::{DialectKind, WorldState};
use rpcql_lsp::util::{is_valid_ident, path_to_uri, ranges_overlap, uri_to_path};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

const TT_KEYWORD: u32 = 0;
const TT_TYPE: u32 = 1;
const TT_STRUCT: u32 = 2;
const TT_ENUM: u32 = 3;
const TT_ENUM_MEMBER: u32 = 4;
const TT_FUNCTION: u32 = 6;
const TT_VARIABLE: u32 = 8;
const TT_PARAMETER: u32 = 9;
const TT_PROPERTY: u32 = 10;
const TT_NAMESPACE: u32 = 11;
const TT_MACRO: u32 = 12;
const TT_COMMENT: u32 = 15;
const TT_OPERATOR: u32 = 16;

const TM_DECLARATION: u32 = 1 << 0;
const TM_DOCUMENTATION: u32 = 1 << 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_lsp_polish_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> PathBuf {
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

fn sqlite_project(name: &str, schema: &str) -> TempProject {
    let proj = TempProject::new(name);
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    proj.write("schema.sql", schema);
    proj
}

fn pos_of(src: &str, needle: &str, byte_offset: usize) -> Position {
    let byte = src
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found in:\n{src}"))
        + byte_offset;
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

fn nth_pos_of(src: &str, needle: &str, occurrence: usize, byte_offset: usize) -> Position {
    let byte = src
        .match_indices(needle)
        .nth(occurrence)
        .unwrap_or_else(|| panic!("occurrence {occurrence} of `{needle}` not found"))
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
    modifiers: u32,
}

fn decode_semantic_tokens(res: SemanticTokensResult) -> Vec<DecodedToken> {
    let SemanticTokensResult::Tokens(tokens) = res else {
        panic!("expected full semantic tokens, got {res:?}");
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
        out.push(DecodedToken {
            line,
            start,
            length: tok.length,
            token_type: tok.token_type,
            modifiers: tok.token_modifiers_bitset,
        });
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

fn hint_labels(hints: Vec<InlayHint>) -> Vec<String> {
    hints
        .into_iter()
        .map(|h| match h.label {
            InlayHintLabel::String(s) => s,
            other => panic!("expected string inlay hint label, got {other:?}"),
        })
        .collect()
}

fn range_contains(outer: Range, inner: Range) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn assert_nested_ranges_valid(syms: &[DocumentSymbol]) {
    for sym in syms {
        assert!(
            range_contains(sym.range, sym.selection_range),
            "symbol `{}` range {:?} does not contain selection_range {:?}",
            sym.name,
            sym.range,
            sym.selection_range
        );
        if let Some(children) = &sym.children {
            assert_nested_ranges_valid(children);
        }
    }
}

struct LspHarness {
    client: Connection,
    handle: Option<thread::JoinHandle<()>>,
    next_id: i32,
    diagnostics: HashMap<Uri, Vec<Diagnostic>>,
}

impl LspHarness {
    fn start() -> Self {
        let (server_conn, client_conn) = Connection::memory();
        let handle = thread::spawn(move || rpcql_lsp::run_loop(&server_conn).unwrap());
        Self {
            client: client_conn,
            handle: Some(handle),
            next_id: 1,
            diagnostics: HashMap::new(),
        }
    }

    fn send_notif<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        self.client
            .sender
            .send(Message::Notification(Notification::new(
                N::METHOD.to_string(),
                params,
            )))
            .unwrap();
    }

    fn open(&mut self, uri: &Uri, version: i32, text: &str) {
        self.send_notif::<DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "rpcql".to_string(),
                version,
                text: text.to_string(),
            },
        });
        self.sync();
    }

    fn change(&mut self, uri: &Uri, version: i32, changes: Vec<TextDocumentContentChangeEvent>) {
        self.send_notif::<DidChangeTextDocument>(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version,
            },
            content_changes: changes,
        });
        self.sync();
    }

    fn change_full(&mut self, uri: &Uri, version: i32, text: &str) {
        self.change(
            uri,
            version,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_string(),
            }],
        );
    }

    fn save(&mut self, uri: &Uri) {
        self.send_notif::<DidSaveTextDocument>(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: None,
        });
        self.sync();
    }

    fn close(&mut self, uri: &Uri) {
        self.send_notif::<DidCloseTextDocument>(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        });
        self.sync();
    }

    fn request<R: lsp_types::request::Request>(&mut self, params: R::Params) -> Result<R::Result, String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request::new(RequestId::from(id), R::METHOD.to_string(), params);
        self.client.sender.send(Message::Request(req)).unwrap();
        loop {
            match self.client.receiver.recv().unwrap() {
                Message::Response(resp) if resp.id == RequestId::from(id) => {
                    if let Some(err) = resp.error {
                        return Err(err.message);
                    }
                    let val = resp.result.unwrap_or(serde_json::Value::Null);
                    return Ok(serde_json::from_value(val).unwrap());
                }
                Message::Notification(n) if n.method == PublishDiagnostics::METHOD => {
                    let p: PublishDiagnosticsParams = serde_json::from_value(n.params).unwrap();
                    self.diagnostics.insert(p.uri, p.diagnostics);
                }
                Message::Notification(_) => continue,
                other => panic!("unexpected message: {other:?}"),
            }
        }
    }

    // Issue a cheap request to drain all preceding diagnostic notifications.
    fn sync(&mut self) {
        let dummy: Uri = "untitled:__sync__".parse().unwrap();
        let _: Option<Hover> = self
            .request::<HoverRequest>(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: dummy },
                    position: Position::new(0, 0),
                },
                work_done_progress_params: Default::default(),
            })
            .unwrap();
    }

    fn diags(&self, uri: &Uri) -> &[Diagnostic] {
        self.diagnostics.get(uri).map(Vec::as_slice).unwrap_or(&[])
    }
}

impl Drop for LspHarness {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.request::<Shutdown>(());
            let _ = self.client.sender.send(Message::Notification(Notification::new(
                Exit::METHOD.to_string(),
                (),
            )));
            let _ = handle.join();
        }
    }
}

fn open_single_doc(proj: &TempProject, rel: &str, src: &str) -> (WorldState, Uri) {
    let path = proj.write(rel, src);
    let uri = path_to_uri(&path).unwrap();
    let mut state = WorldState::new();
    let _ = state.open_doc(uri.clone(), 1, src.to_string());
    (state, uri)
}

// Semantic tokens

#[test]
fn semantic_tokens_utf16_offsets_for_emoji_and_multibyte_utf8() {
    let proj = sqlite_project(
        "sem_utf16",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "fn greet() {\n    let s = \"😀é中\"; /* 🚀 */ let n = 42;\n    n\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(diags.is_empty(), "{diags:?}");

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));

    // "😀" is 4 UTF-8 bytes / 2 UTF-16 units; "é" is 2/1; "中" is 3/1; quotes are 1 each -> length 6.
    let str_tok = token_at(&tokens, pos_of(src, "\"😀é中\"", 0)).expect("string token");
    assert_eq!(str_tok.line, 1);
    assert_eq!(str_tok.start, 12);
    assert_eq!(str_tok.length, 6);

    // Block comment "/* 🚀 */": 2 + 1 + 2 + 1 + 2 = 8 UTF-16 units.
    let cmt_tok = token_at(&tokens, pos_of(src, "/* 🚀 */", 0)).expect("block comment token");
    assert_eq!(cmt_tok.line, 1);
    assert_eq!(cmt_tok.start, 20);
    assert_eq!(cmt_tok.length, 8);
    assert_eq!(cmt_tok.token_type, TT_COMMENT);

    // `let n = 42` after emoji string and emoji comment must have exact UTF-16 columns.
    let let_tok = token_at(&tokens, pos_of(src, "let n", 0)).expect("let token");
    assert_eq!(let_tok.start, 29);
    assert_eq!(let_tok.length, 3);
    assert_eq!(let_tok.token_type, TT_KEYWORD);

    let n_tok = token_at(&tokens, pos_of(src, "let n", 4)).expect("n token");
    assert_eq!(n_tok.start, 33);
    assert_eq!(n_tok.length, 1);
    assert_eq!(n_tok.token_type, TT_VARIABLE);
    assert_ne!(n_tok.modifiers & TM_DECLARATION, 0);

    // Hover using UTF-16 position after emoji also hits `n`.
    let h = hover_text(features::hover(doc, Position::new(1, 33))).unwrap();
    assert!(h.contains("n: int"), "{h}");
}

#[test]
fn semantic_tokens_comments_doc_four_slash_crlf_and_unterminated() {
    let proj = sqlite_project("sem_comments", "");
    let src = concat!(
        "// line comment 😀\r\n",
        "//// four slashes not doc\r\n",
        "/// doc line 1\r\n",
        "/// doc line 2 🚀\r\n",
        "/* block one\r\n",
        "\r\n",
        "   block three 中 */\r\n",
        "fn ok() { 1 }\r\n",
        "/* unterminated\r\n",
        "still comment",
    );
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(
        diags.iter().any(|d| d.message.contains("unterminated block comment")),
        "{diags:?}"
    );

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));

    let line0 = token_at(&tokens, Position::new(0, 0)).expect("line comment");
    assert_eq!(line0.token_type, TT_COMMENT);
    assert_eq!(line0.modifiers, 0);
    assert_eq!(line0.length, "// line comment ".len() as u32 + 2);

    let four = token_at(&tokens, Position::new(1, 0)).expect("four slash comment");
    assert_eq!(four.token_type, TT_COMMENT);
    assert_eq!(four.modifiers, 0);

    let doc1 = token_at(&tokens, Position::new(2, 0)).expect("doc comment 1");
    assert_eq!(doc1.token_type, TT_COMMENT);
    assert_eq!(doc1.modifiers, TM_DOCUMENTATION);

    let doc2 = token_at(&tokens, Position::new(3, 0)).expect("doc comment 2");
    assert_eq!(doc2.token_type, TT_COMMENT);
    assert_eq!(doc2.modifiers, TM_DOCUMENTATION);
    assert_eq!(doc2.length, "/// doc line 2 ".len() as u32 + 2);

    // Multi-line block comment emits tokens for lines 4 and 6, skipping empty line 5.
    let b4 = token_at(&tokens, Position::new(4, 0)).expect("block line 4");
    assert_eq!(b4.token_type, TT_COMMENT);
    assert_eq!(b4.length, "/* block one".len() as u32);
    assert!(token_at(&tokens, Position::new(5, 0)).is_none());
    let b6 = token_at(&tokens, Position::new(6, 0)).expect("block line 6");
    assert_eq!(b6.token_type, TT_COMMENT);
    assert_eq!(b6.length, "   block three ".len() as u32 + 1 + " */".len() as u32);

    // Unterminated block comment still yields comment tokens for both trailing lines.
    assert_eq!(token_at(&tokens, Position::new(8, 0)).unwrap().token_type, TT_COMMENT);
    assert_eq!(token_at(&tokens, Position::new(9, 0)).unwrap().token_type, TT_COMMENT);
}

#[test]
fn semantic_tokens_schema_table_cast_modifiers_and_operators() {
    let proj = sqlite_project(
        "sem_schema_cast",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

type Label = text;

struct Boxed {
    val: Maybe<List<int>>,
}

enum Color {
    Red,
}

fn to_label(n: int) -> Label {
    let raw = cast(n, text);
    let aliased = cast(n, Label);
    let _c = Color::Red;
    let _b = Boxed { val: unknown };
    let _same = (n == 1) && (n != 2);
    raw
}

query find_labels() {
    schema::users
        .filter(\\r -> r.id >= 1)
        .map(\\r -> { s: cast(r.id, text), name: r.name })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(diags.is_empty(), "{diags:?}");

    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));

    // Monotonic non-decreasing positions and positive lengths.
    for w in tokens.windows(2) {
        assert!((w[0].line, w[0].start) <= (w[1].line, w[1].start), "{w:?}");
    }
    assert!(tokens.iter().all(|t| t.length > 0));

    // `schema::users` in import and in query expression.
    assert_eq!(token_at(&tokens, pos_of(src, "schema::users;", 0)).unwrap().token_type, TT_KEYWORD);
    assert_eq!(token_at(&tokens, pos_of(src, "schema::users;", 8)).unwrap().token_type, TT_NAMESPACE);
    assert_eq!(token_at(&tokens, pos_of(src, "schema::users\n", 0)).unwrap().token_type, TT_KEYWORD);
    assert_eq!(token_at(&tokens, pos_of(src, "schema::users\n", 8)).unwrap().token_type, TT_NAMESPACE);

    // `Maybe` and `List` are highlighted as TYPE.
    assert_eq!(token_at(&tokens, pos_of(src, "Maybe<", 0)).unwrap().token_type, TT_TYPE);
    assert_eq!(token_at(&tokens, pos_of(src, "List<", 0)).unwrap().token_type, TT_TYPE);

    // `cast` in script expr (scalar + type alias) and inside qexpr.
    assert_eq!(token_at(&tokens, pos_of(src, "cast(n, text)", 0)).unwrap().token_type, TT_MACRO);
    assert_eq!(token_at(&tokens, pos_of(src, "cast(n, text)", 8)).unwrap().token_type, TT_TYPE);
    assert_eq!(token_at(&tokens, pos_of(src, "cast(n, Label)", 0)).unwrap().token_type, TT_MACRO);
    assert_eq!(token_at(&tokens, pos_of(src, "cast(n, Label)", 8)).unwrap().token_type, TT_TYPE);
    assert_eq!(token_at(&tokens, pos_of(src, "cast(r.id, text)", 0)).unwrap().token_type, TT_MACRO);
    assert_eq!(token_at(&tokens, pos_of(src, "cast(r.id, text)", 11)).unwrap().token_type, TT_TYPE);

    // Declaration modifier on definitions, cleared on references.
    let s_def = token_at(&tokens, pos_of(src, "struct Boxed", 7)).unwrap();
    assert_eq!((s_def.token_type, s_def.modifiers), (TT_STRUCT, TM_DECLARATION));
    let s_use = token_at(&tokens, pos_of(src, "= Boxed {", 2)).unwrap();
    assert_eq!((s_use.token_type, s_use.modifiers), (TT_STRUCT, 0));

    let e_def = token_at(&tokens, pos_of(src, "enum Color", 5)).unwrap();
    assert_eq!((e_def.token_type, e_def.modifiers), (TT_ENUM, TM_DECLARATION));
    let v_def = token_at(&tokens, pos_of(src, "    Red,", 4)).unwrap();
    assert_eq!((v_def.token_type, v_def.modifiers), (TT_ENUM_MEMBER, TM_DECLARATION));
    let v_use = token_at(&tokens, pos_of(src, "Color::Red", 7)).unwrap();
    assert_eq!((v_use.token_type, v_use.modifiers), (TT_ENUM_MEMBER, 0));

    let f_def = token_at(&tokens, pos_of(src, "val: Maybe", 0)).unwrap();
    assert_eq!((f_def.token_type, f_def.modifiers), (TT_PROPERTY, TM_DECLARATION));

    let q_def = token_at(&tokens, pos_of(src, "query find_labels", 6)).unwrap();
    assert_eq!((q_def.token_type, q_def.modifiers), (TT_FUNCTION, TM_DECLARATION));

    let row_param = token_at(&tokens, pos_of(src, "\\r -> r.id", 1)).unwrap();
    assert_eq!(row_param.token_type, TT_PARAMETER);

    // Operators.
    assert_eq!(token_at(&tokens, pos_of(src, "-> Label", 0)).unwrap().token_type, TT_OPERATOR);
    assert_eq!(token_at(&tokens, pos_of(src, "&&", 0)).unwrap().token_type, TT_OPERATOR);
}

#[test]
#[ignore = "BUG: classify_token omits `First` and `One` (only checks `Maybe` and `List`), so `First<R>` and `One<R>` receive no semantic token"]
fn semantic_tokens_first_and_one_are_highlighted_as_types() {
    let proj = sqlite_project("sem_first_one", "");
    let src = "\
struct Envelope {
    m: Maybe<int>,
    l: List<int>,
    f: First<{ id: int }>,
    o: One<{ id: int }>,
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());
    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));

    assert_eq!(token_at(&tokens, pos_of(src, "Maybe<", 0)).map(|t| t.token_type), Some(TT_TYPE));
    assert_eq!(token_at(&tokens, pos_of(src, "List<", 0)).map(|t| t.token_type), Some(TT_TYPE));
    assert_eq!(token_at(&tokens, pos_of(src, "First<", 0)).map(|t| t.token_type), Some(TT_TYPE));
    assert_eq!(token_at(&tokens, pos_of(src, "One<", 0)).map(|t| t.token_type), Some(TT_TYPE));
}

#[test]
fn semantic_tokens_suite_contextual_keywords_edge_cases() {
    let proj = sqlite_project(
        "sem_suite_edges",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\nCREATE TABLE seed (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
struct Wrap { v: int }

suite first_suite {
    import other::db as test;

    /// doc before db
    db base {
        seed { { id: 1 } }
    }

    db child from other::s::from {
        users { { id: 2 } }
    }

    /// doc before test
    test with_record(arg: { a: int }) using other::s::using {
        if true {
            seed users { { id: 3 } };
            seed seed { { id: 4 } };
        }
        let seed = Wrap { v: 1 };
        let _x = seed.v;
    } params {
        \"case\": { a: 1 },
    }

    test no_params() {}
    db after_test {}
    params_not_kw_after_db
}

fn between() {
    let db = 1;
    let test = 2;
    let from = 3;
    let using = 4;
    let params = 5;
    db + test + from + using + params
}

suite second_suite {
    test solo() {}
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/suite_test.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    let is_kw = |needle: &str, off: usize| {
        token_at(&tokens, pos_of(src, needle, off)).is_some_and(|t| t.token_type == TT_KEYWORD)
    };

    // Inside `import ...;` neither `db` nor `test` is a contextual keyword.
    assert!(!is_kw("other::db as test", 7));
    assert!(!is_kw("other::db as test", 13));

    // Qualified `from` and `using` highlight only the keyword, not the trailing segment.
    assert!(is_kw("db child from other::s::from", 9));
    assert!(!is_kw("db child from other::s::from", 24));
    assert!(is_kw(") using other::s::using", 2));
    assert!(!is_kw(") using other::s::using", 18));

    // `db` after doc comment, `test` after doc comment, record type inside test params.
    assert!(is_kw("db base", 0));
    assert!(!is_kw("seed { { id: 1 } }", 0));
    assert!(is_kw("test with_record", 0));

    // `seed` inside nested `if` block, and `seed seed { ... }`.
    assert!(is_kw("seed users {", 0));
    assert!(is_kw("seed seed {", 0));
    assert!(!is_kw("seed seed {", 5));
    assert!(!is_kw("let seed = Wrap", 4));
    assert!(!is_kw("seed.v", 0));

    // `params` with nested braces followed by `test no_params` then `db after_test`.
    assert!(is_kw("} params {", 2));
    assert!(is_kw("test no_params", 0));
    assert!(is_kw("db after_test", 0));

    // Between suites none are keywords; second suite restores keyword highlighting.
    assert!(!is_kw("let db = 1", 4));
    assert!(!is_kw("let params = 5", 4));
    assert!(is_kw("test solo", 0));
}

#[test]
fn semantic_tokens_params_after_db_block_is_not_keyword() {
    let proj = sqlite_project("sem_params_db", "");
    let src = "suite s {\n    db base {}\n    params {}\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let tokens = decode_semantic_tokens(features::semantic_tokens_full(doc));
    assert!(
        token_at(&tokens, pos_of(src, "params {}", 0))
            .is_none_or(|t| t.token_type != TT_KEYWORD)
    );
}

// Diagnostics, incremental edits, invalid UTF-8, and syntax errors

#[test]
fn server_capabilities_and_full_sync_edit_lifecycle() {
    let caps = rpcql_lsp::server_capabilities();
    assert_eq!(
        caps.text_document_sync,
        Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL))
    );
    assert!(caps.hover_provider.is_some());
    assert_eq!(caps.definition_provider, Some(OneOf::Left(true)));
    assert_eq!(caps.references_provider, Some(OneOf::Left(true)));
    assert_eq!(caps.document_highlight_provider, Some(OneOf::Left(true)));
    assert_eq!(caps.document_symbol_provider, Some(OneOf::Left(true)));
    assert!(caps.folding_range_provider.is_some());
    assert_eq!(caps.inlay_hint_provider, Some(OneOf::Left(true)));
    assert!(caps.rename_provider.is_some());
    assert_eq!(
        caps.completion_provider.unwrap().trigger_characters,
        Some(vec![".".to_string(), ":".to_string()])
    );
    assert_eq!(
        caps.signature_help_provider.unwrap().trigger_characters,
        Some(vec!["(".to_string(), ",".to_string()])
    );
    assert!(caps.semantic_tokens_provider.is_some());

    let proj = sqlite_project(
        "diag_lifecycle",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let file = proj.write("rpcql/queries.rpcql", "fn ok() { 1 }\n");
    let uri = path_to_uri(&file).unwrap();

    let mut lsp = LspHarness::start();
    lsp.open(&uri, 1, "fn ok() { 1 }\n");
    assert!(lsp.diags(&uri).is_empty());

    // Syntax error.
    lsp.change_full(&uri, 2, "fn broken( { 1 }\n");
    assert!(!lsp.diags(&uri).is_empty());

    // Type error.
    lsp.change_full(&uri, 3, "fn bad() -> int { \"not an int\" }\n");
    assert!(!lsp.diags(&uri).is_empty());

    // Lex error.
    lsp.change_full(&uri, 4, "fn lex() { \"unterminated }\n");
    assert!(!lsp.diags(&uri).is_empty());

    // Analysis error (unprojected top-level query).
    lsp.change_full(&uri, 5, "query raw() { schema::users }\n");
    assert!(
        lsp.diags(&uri)
            .iter()
            .any(|d| d.message.contains("explicitly project")),
        "{:?}",
        lsp.diags(&uri)
    );

    // Multiple full content changes in one didChange notification uses the last change.
    lsp.change(
        &uri,
        6,
        vec![
            TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "fn still_bad( {".to_string(),
            },
            TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "fn recovered() { 2 }\n".to_string(),
            },
        ],
    );
    assert!(lsp.diags(&uri).is_empty(), "{:?}", lsp.diags(&uri));

    // Empty content_changes is a no-op.
    lsp.change(&uri, 7, vec![]);
    assert!(lsp.diags(&uri).is_empty());

    // Save keeps diagnostics clean; breaking and closing clears diagnostics.
    lsp.save(&uri);
    assert!(lsp.diags(&uri).is_empty());
    lsp.change_full(&uri, 8, "fn bad() -> int { true }\n");
    assert!(!lsp.diags(&uri).is_empty());
    lsp.close(&uri);
    assert!(lsp.diags(&uri).is_empty());
}

#[test]
fn diagnostics_cross_file_overlay_and_error_isolation() {
    let proj = sqlite_project(
        "diag_overlay",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let lib_path = proj.write("rpcql/lib.rpcql", "fn helper(x: int) -> int { x + 1 }\n");
    let app_path = proj.write(
        "rpcql/queries.rpcql",
        "import lib::helper;\nfn main() -> int { helper(1) }\n",
    );
    let lib_uri = path_to_uri(&lib_path).unwrap();
    let app_uri = path_to_uri(&app_path).unwrap();

    let mut lsp = LspHarness::start();
    lsp.open(&lib_uri, 1, "fn helper(x: int) -> int { x + 1 }\n");
    lsp.open(&app_uri, 1, "import lib::helper;\nfn main() -> int { helper(1) }\n");
    assert!(lsp.diags(&lib_uri).is_empty());
    assert!(lsp.diags(&app_uri).is_empty());

    // Change `helper` signature in memory (without saving to disk): `app` immediately reports error.
    lsp.change_full(&lib_uri, 2, "fn helper(x: text) -> text { x }\n");
    assert!(lsp.diags(&lib_uri).is_empty());
    assert!(!lsp.diags(&app_uri).is_empty());

    // Introduce a syntax error in `lib`: it must stay isolated to `lib`'s diagnostics, not `app`'s.
    lsp.change_full(&lib_uri, 3, "fn helper(x: int) -> int { @@@ }\n");
    assert!(!lsp.diags(&lib_uri).is_empty());
    assert!(
        lsp.diags(&app_uri)
            .iter()
            .all(|d| !d.message.contains("unexpected character")),
        "{:?}",
        lsp.diags(&app_uri)
    );

    // Fix `lib` in memory: both clear.
    lsp.change_full(&lib_uri, 4, "fn helper(x: int) -> int { x + 2 }\n");
    assert!(lsp.diags(&lib_uri).is_empty());
    assert!(lsp.diags(&app_uri).is_empty());

    // Open a brand-new unsaved module in memory and import it from `app`.
    let unsaved_uri = path_to_uri(&proj.path("rpcql/unsaved.rpcql")).unwrap();
    lsp.open(&unsaved_uri, 1, "fn extra() -> int { 7 }\n");
    lsp.change_full(
        &app_uri,
        2,
        "import unsaved::extra;\nfn main() -> int { extra() }\n",
    );
    assert!(lsp.diags(&app_uri).is_empty(), "{:?}", lsp.diags(&app_uri));
}

#[test]
#[ignore = "BUG: WorldState::close_doc does not reanalyze open siblings, leaving stale diagnostics from closed unsaved overlays"]
fn diagnostics_closing_unsaved_broken_module_reanalyzes_siblings() {
    let proj = sqlite_project("diag_close_sibling", "");
    let lib_path = proj.write("rpcql/lib.rpcql", "fn helper(x: int) -> int { x }\n");
    let app_path = proj.write(
        "rpcql/queries.rpcql",
        "import lib::helper;\nfn main() -> int { helper(1) }\n",
    );
    let lib_uri = path_to_uri(&lib_path).unwrap();
    let app_uri = path_to_uri(&app_path).unwrap();

    let mut lsp = LspHarness::start();
    lsp.open(&lib_uri, 1, "fn helper(x: int) -> int { x }\n");
    lsp.open(&app_uri, 1, "import lib::helper;\nfn main() -> int { helper(1) }\n");
    assert!(lsp.diags(&app_uri).is_empty());

    // Break `lib` in memory without writing to disk.
    lsp.change_full(&lib_uri, 2, "fn helper(x: text) -> text { x }\n");
    assert!(!lsp.diags(&app_uri).is_empty());

    // Closing `lib` discards the unsaved overlay, so `app` should recover against on-disk `lib`.
    lsp.close(&lib_uri);
    assert!(lsp.diags(&app_uri).is_empty(), "stale diags: {:?}", lsp.diags(&app_uri));
}

#[test]
fn invalid_utf8_and_broken_project_files_report_diagnostics_without_panic() {
    let proj = sqlite_project(
        "invalid_utf8",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let schema_path = proj.path("schema.sql");
    let config_path = proj.path("rpcql.toml");
    let schema_uri = path_to_uri(&schema_path).unwrap();
    let config_uri = path_to_uri(&config_path).unwrap();
    let app_path = proj.write(
        "rpcql/queries.rpcql",
        "query q() { schema::users.map(\\u -> { id: u.id }) }\n",
    );
    let app_uri = path_to_uri(&app_path).unwrap();

    // Closed sibling with invalid UTF-8 bytes must be skipped safely during project scanning.
    proj.write_bytes("rpcql/corrupt_sibling.rpcql", &[0xff, 0xfe, 0x00, 0x80]);

    let mut state = WorldState::new();
    let _ = state.open_doc(
        app_uri.clone(),
        1,
        "query q() { schema::users.map(\\u -> { id: u.id }) }\n".to_string(),
    );
    assert!(rpcql_lsp::state::diagnostics_for(state.get(&app_uri).unwrap()).is_empty());
    let _ = features::references(&state, state.get(&app_uri).unwrap(), Position::new(0, 22), true);

    // Replace `schema.sql` with invalid UTF-8: produces project diagnostic at (0, 0) while preserving catalog.
    proj.write_bytes("schema.sql", &[0xff, 0xfe, 0xfd]);
    let _ = state.on_watched_files_changed(std::slice::from_ref(&schema_uri));
    let doc = state.get(&app_uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(
        diags.iter().any(|d| d.range == Range::new(Position::new(0, 0), Position::new(0, 0))),
        "{diags:?}"
    );
    assert!(doc.catalog.get("users").is_some(), "previous valid catalog should be retained");

    // Replace `schema.sql` with invalid SQL: still keeps catalog and reports project error.
    proj.write("schema.sql", "CREATE TABLE broken (;;;");
    let _ = state.on_watched_files_changed(std::slice::from_ref(&schema_uri));
    let doc = state.get(&app_uri).unwrap();
    assert!(!rpcql_lsp::state::diagnostics_for(doc).is_empty());
    assert!(doc.catalog.get("users").is_some());

    // Restore `schema.sql` -> error clears.
    proj.write("schema.sql", "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n");
    let _ = state.on_watched_files_changed(std::slice::from_ref(&schema_uri));
    assert!(rpcql_lsp::state::diagnostics_for(state.get(&app_uri).unwrap()).is_empty());

    // Invalid UTF-8 in `rpcql.toml`.
    proj.write_bytes("rpcql.toml", &[0x80, 0x81, 0xff]);
    let _ = state.on_watched_files_changed(std::slice::from_ref(&config_uri));
    assert!(!rpcql_lsp::state::diagnostics_for(state.get(&app_uri).unwrap()).is_empty());

    // Unknown dialect in `rpcql.toml`.
    proj.write("rpcql.toml", "dialect = \"oracle\"\nschema = \"schema.sql\"\n");
    let _ = state.on_watched_files_changed(std::slice::from_ref(&config_uri));
    let diags = rpcql_lsp::state::diagnostics_for(state.get(&app_uri).unwrap());
    assert!(diags.iter().any(|d| d.message.contains("unknown dialect")), "{diags:?}");

    // Imported module with invalid UTF-8 bytes on disk reports diagnostic without panicking.
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    let _ = state.on_watched_files_changed(std::slice::from_ref(&config_uri));
    proj.write_bytes("rpcql/bad_mod.rpcql", &[0xff, 0xfe]);
    let _ = state.update_doc(&app_uri, 2, "import bad_mod::foo;\nfn x() { 1 }\n".to_string());
    assert!(!rpcql_lsp::state::diagnostics_for(state.get(&app_uri).unwrap()).is_empty());

    // Non-`file://` URI falls back to `Mock` dialect cleanly.
    let untitled: Uri = "untitled:scratch.rpcql".parse().unwrap();
    let _ = state.open_doc(untitled.clone(), 1, "fn f() { 1 }\n".to_string());
    assert_eq!(state.get(&untitled).unwrap().dialect.as_dialect().name(), "mock");
}

#[test]
fn server_unknown_method_and_malformed_notification_handling() {
    let lsp = LspHarness::start();
    // Malformed notification is ignored without crashing the loop.
    lsp.client
        .sender
        .send(Message::Notification(Notification::new(
            DidOpenTextDocument::METHOD.to_string(),
            serde_json::json!({"bogus": true}),
        )))
        .unwrap();

    // Unknown method returns MethodNotFound with matching id.
    let req = Request::new(
        RequestId::from(77),
        "workspace/definitelyUnknown".to_string(),
        serde_json::json!({}),
    );
    lsp.client.sender.send(Message::Request(req)).unwrap();
    let resp = match lsp.client.receiver.recv().unwrap() {
        Message::Response(r) => r,
        other => panic!("expected response, got {other:?}"),
    };
    assert_eq!(resp.id, RequestId::from(77));
    assert_eq!(resp.error.unwrap().code, ErrorCode::MethodNotFound as i32);
}

#[test]
#[ignore = "BUG: unwrap_extract replies with RequestId(0) instead of the original request id on InvalidParams"]
fn server_invalid_params_preserves_request_id() {
    let lsp = LspHarness::start();
    let req = Request::new(
        RequestId::from(42),
        HoverRequest::METHOD.to_string(),
        serde_json::json!({"not": "hover params"}),
    );
    lsp.client.sender.send(Message::Request(req)).unwrap();
    let resp = match lsp.client.receiver.recv().unwrap() {
        Message::Response(r) => r,
        other => panic!("expected response, got {other:?}"),
    };
    assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams as i32);
    assert_eq!(resp.id, RequestId::from(42));
}

#[test]
#[ignore = "BUG: analyze_with_loader calls check_graph_and_analyze which skips check_all_suites, so type errors inside suite tests emit zero diagnostics"]
fn diagnostics_type_error_inside_suite_test_is_reported() {
    let proj = sqlite_project("diag_suite_type_err", "");
    let src = "suite s {\n    test bad() {\n        let x: int = \"wrong\";\n    }\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let diags = rpcql_lsp::state::diagnostics_for(state.get(&uri).unwrap());
    assert!(!diags.is_empty(), "expected type error diagnostic inside suite test");
}

// Hover and doc comments

#[test]
fn hover_doc_comments_on_structs_enums_queries_modifies_fields_and_cast() {
    let proj = sqlite_project(
        "hover_docs",
        "CREATE TABLE items (\n\
             id INTEGER PRIMARY KEY,\n\
             name TEXT NOT NULL,\n\
             status TEXT NOT NULL DEFAULT 'open',\n\
             label TEXT GENERATED ALWAYS AS (name || ':' || status) STORED\n\
         );\n",
    );
    let src = "\
import schema::items;

/// Item identifier alias.
type ItemId = int;

/// Payload describing an item filter.
struct ItemFilter {
    /// Minimum item identifier.
    min_id: ItemId,
}

/// Lifecycle state.
enum State {
    /// Newly created.
    Open,
    /// Closed with a reason.
    Closed {
        /// Explanation text.
        reason: text,
    },
}

/// Helper converting an id to text.
fn fmt_id(id: ItemId) -> text {
    cast(id, text)
}

/// Fetch matching items.
query list_items(f: ItemFilter) {
    let _s = State::Closed { reason: fmt_id(f.min_id) };
    let _o = State::Open;
    items
        .filter(\\row -> row.id >= f.min_id)
        .map(\\row -> { id: row.id, tag: cast(row.id, text), name: row.name })
}

/// Insert a new item.
modify create_item(name: text) {
    items.insert({ name: name }).returning(\\row -> { id: row.id })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(diags.is_empty(), "{diags:?}");

    let h_at = |needle: &str, off: usize| hover_text(features::hover(doc, pos_of(src, needle, off))).unwrap();

    // Struct and doc at def and use.
    let hs = h_at("struct ItemFilter", 8);
    assert!(hs.contains("struct ItemFilter") && hs.contains("Payload describing an item filter."), "{hs}");
    let hsu = h_at("f: ItemFilter", 4);
    assert!(hsu.contains("Payload describing an item filter."), "{hsu}");

    // Struct field at def and use.
    let hfd = h_at("min_id: ItemId", 2);
    assert!(hfd.contains("ItemFilter.min_id") && hfd.contains("Minimum item identifier."), "{hfd}");
    let hfu = h_at("f.min_id)", 3);
    assert!(hfu.contains("ItemFilter.min_id: int") && hfu.contains("Minimum item identifier."), "{hfu}");

    // Enum and variants.
    let he = h_at("enum State", 6);
    assert!(he.contains("enum State") && he.contains("Lifecycle state."), "{he}");
    let hv = h_at("State::Open", 8);
    assert!(hv.contains("State::Open") && hv.contains("Newly created."), "{hv}");
    let hvc = h_at("State::Closed", 8);
    assert!(hvc.contains("State::Closed") && hvc.contains("Closed with a reason."), "{hvc}");

    // Type alias.
    let ht = h_at("type ItemId", 6);
    assert!(ht.contains("type ItemId") && ht.contains("Item identifier alias."), "{ht}");

    // Query and modify (def site) with doc comments and signatures.
    let hq = h_at("query list_items", 7);
    assert!(hq.contains("list_items") && hq.contains("Fetch matching items."), "{hq}");
    let hm = h_at("modify create_item", 8);
    assert!(hm.contains("create_item") && hm.contains("Insert a new item."), "{hm}");

    // `cast` builtin in script and qexpr, plus target scalar type.
    let hc1 = h_at("cast(id, text)", 1);
    assert!(hc1.contains("cast(value: S, target_type: T) -> T") && hc1.contains("Explicitly convert"), "{hc1}");
    let hc2 = h_at("cast(row.id, text)", 1);
    assert!(hc2.contains("cast(value: S, target_type: T) -> T"), "{hc2}");
    let hct = h_at("cast(id, text)", 10);
    assert!(hct.contains("scalar text // sqlite"), "{hct}");

    // Table with DEFAULT and GENERATED markers.
    let htbl = h_at("schema::items", 9);
    assert!(htbl.contains("/* DEFAULT */"), "{htbl}");
    assert!(htbl.contains("/* GENERATED */"), "{htbl}");

    // RelOp and ModOp hover.
    let hrel = h_at(".filter(", 2);
    assert!(hrel.contains(".filter(") && hrel.contains("Keep rows"), "{hrel}");
    let hret = h_at(".returning(", 2);
    assert!(hret.contains(".returning("), "{hret}");

    // Column hover.
    let hcol = h_at("row.name }", 5);
    assert!(hcol.contains("column name: text"), "{hcol}");

    // Hover immediately after identifier end (`offset - 1` fallback).
    let hafter = hover_text(features::hover(doc, pos_of(src, "fmt_id(f.min_id)", 6))).unwrap();
    assert!(hafter.contains("Helper converting an id to text."), "{hafter}");

    // Hover on whitespace returns None.
    assert!(features::hover(doc, Position::new(1, 0)).is_none());
}

#[test]
#[ignore = "BUG: checker records neither definition nor literal-site SymbolKind::StructField entries for enum struct-variant fields, so hover returns None on `reason: text` and only `State` on `State::Closed { reason: ... }`"]
fn hover_enum_struct_variant_field_shows_field_doc() {
    let proj = sqlite_project("hover_ev_field", "");
    let src = "\
enum State {
    Closed {
        /// Explanation text.
        reason: text,
    },
}
fn f() -> State {
    State::Closed { reason: \"done\" }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());
    let h_def = hover_text(features::hover(doc, pos_of(src, "reason: text,", 2)));
    assert!(h_def.as_deref().is_some_and(|v| v.contains("Explanation text.")), "def hover: {h_def:?}");
    let h_lit = hover_text(features::hover(doc, pos_of(src, "reason: \"done\"", 2))).unwrap();
    assert!(h_lit.contains("Explanation text."), "lit hover: {h_lit}");
}

#[test]
fn hover_on_literal_and_dialect_fn() {
    let proj = sqlite_project(
        "hover_lit",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
fn f() {
    42
}
query q() {
    schema::users.filter(\\r -> lower(r.name) == \"a\").map(\\r -> { id: r.id })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));
    let h_lit = hover_text(features::hover(doc, pos_of(src, "42", 0))).unwrap();
    assert!(h_lit.contains("int"), "{h_lit}");
    let h_fn = hover_text(features::hover(doc, pos_of(src, "lower(", 2))).unwrap();
    assert!(h_fn.contains("// dialect: sqlite") && h_fn.contains("fn lower("), "{h_fn}");
}

#[test]
#[ignore = "BUG: format_symbol_hover_header looks up cross-file def_span in the current file's Span-keyed signatures map, returning the colliding local function's signature"]
fn hover_cross_file_function_does_not_show_colliding_local_signature() {
    let proj = sqlite_project("hover_xfile_sig", "");
    // Place `bump` at byte offset 3..7 in `common.rpcql`, matching `evil` at byte offset 3..7 in `queries.rpcql`.
    let common_src = "fn bump(x: int) -> int { x + 1 }\n";
    let app_src = "fn evil(a: text, b: bool) -> bool { b }\nfn caller() -> int { common::bump(1) }\n";
    proj.write("rpcql/common.rpcql", common_src);
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", app_src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());

    let h = hover_text(features::hover(doc, pos_of(app_src, "common::bump", 9))).unwrap();
    assert!(!h.contains("evil"), "hover collided with local fn signature: {h}");
    assert!(h.contains("bump(x: int) -> int"), "expected cross-file signature, got: {h}");
}

// Completions

#[test]
fn completion_dot_on_rel_mod_record_struct_and_materialized_unit() {
    let proj = sqlite_project(
        "comp_dot",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER NOT NULL);\n",
    );

    // `rel` receiver.
    let rel_src = "import schema::users;\nquery q() {\n    users.\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/rel_c.rpcql", rel_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(rel_src, "users.", 6),
    ));
    for expected in [
        "filter",
        "map",
        "filter_join",
        "exclude_join",
        "window",
        "first",
        "one",
        "lock_for_update",
        "lock_for_share",
        "update_from_join",
        "insert",
        "update",
        "delete",
    ] {
        assert!(labels.iter().any(|l| l == expected), "missing `{expected}` in {labels:?}");
    }
    assert!(!labels.iter().any(|l| l == "on_conflict"));

    // `mod` receiver.
    let mod_src = "import schema::users;\nmodify m() {\n    users.insert({ name: \"a\", age: 1 }).\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/mod_c.rpcql", mod_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(mod_src, ").", 2),
    ));
    assert!(labels.iter().any(|l| l == "on_conflict"), "{labels:?}");
    assert!(labels.iter().any(|l| l == "returning"), "{labels:?}");
    assert!(!labels.iter().any(|l| l == "filter"), "{labels:?}");

    // Projected `record` receiver only exposes projected fields.
    let rec_src = "import schema::users;\nquery q() {\n    users.map(\\u -> { only_id: u.id }).filter(\\r -> r. == 1)\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/rec_c.rpcql", rec_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(rec_src, "r. ==", 2),
    ));
    assert_eq!(labels, vec!["only_id"]);

    // Same-file `struct` receiver in script and captured inside qexpr.
    let struct_src = "\
struct Opts { min_id: int, tag: text }
query q(o: Opts) {
    let _x = o.;
    schema::users.filter(\\u -> u.id >= o. ).map(\\u -> { id: u.id })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/struct_c.rpcql", struct_src);
    let doc = state.get(&uri).unwrap();
    let script_labels = completion_labels(features::completion(doc, pos_of(struct_src, "o.;", 2)));
    assert!(script_labels.contains(&"min_id".to_string()) && script_labels.contains(&"tag".to_string()), "{script_labels:?}");
    let qexpr_labels = completion_labels(features::completion(doc, pos_of(struct_src, "o. )", 2)));
    assert!(qexpr_labels.contains(&"min_id".to_string()) && qexpr_labels.contains(&"tag".to_string()), "{qexpr_labels:?}");

    // Direct check that `features::completion` unwraps `InfType::Materialized(Struct)` when present.
    let mat_src = "struct Dash { users: rel { id: int }, total: int }\n";
    let (mut state, uri) = open_single_doc(&proj, "rpcql/mat_c.rpcql", mat_src);
    let doc = state.documents.get_mut(&uri).unwrap();
    doc.analysis.semantics.dot_completions.push(DotCompletion {
        cursor: Span::new(mat_src.len(), mat_src.len()),
        receiver_type: InfType::materialized(InfType::Struct {
            id: StructId(0),
            name: "Dash".to_string(),
            args: vec![],
        }),
        in_query_expr: false,
    });
    let idx = LineIndex::new(mat_src);
    let (l, c) = idx.line_col_utf16(mat_src, mat_src.len());
    let mat_labels = completion_labels(features::completion(doc, Position::new(l, c)));
    assert!(mat_labels.contains(&"users".to_string()) && mat_labels.contains(&"total".to_string()), "{mat_labels:?}");
}

#[test]
#[ignore = "BUG: dot completion does not match InfType::First(_) or InfType::One(_), returning no completions instead of lock_for_update/lock_for_share"]
fn completion_dot_on_first_and_one_offers_row_lock_ops() {
    let proj = TempProject::new("comp_first_one");
    proj.write(
        "rpcql.toml",
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    proj.write("schema.sql", "CREATE TABLE users (id BIGINT PRIMARY KEY);\n");

    let first_src = "import schema::users;\nquery q() {\n    users.map(\\u -> { id: u.id }).first().\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/f.rpcql", first_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(first_src, "first().", 8),
    ));
    assert!(labels.iter().any(|l| l == "lock_for_update"), "First labels: {labels:?}");
    assert!(labels.iter().any(|l| l == "lock_for_share"), "First labels: {labels:?}");

    let one_src = "import schema::users;\nquery q() {\n    users.map(\\u -> { id: u.id }).one().\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/o.rpcql", one_src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(one_src, "one().", 6),
    ));
    assert!(labels.iter().any(|l| l == "lock_for_update"), "One labels: {labels:?}");
    assert!(labels.iter().any(|l| l == "lock_for_share"), "One labels: {labels:?}");
}

#[test]
#[ignore = "BUG: dot completion on InfType::Struct only inspects doc.analysis.program.items, so imported structs yield empty completions"]
fn completion_dot_on_imported_struct() {
    let proj = sqlite_project("comp_imp_struct", "");
    proj.write("rpcql/common.rpcql", "struct Filter { min_id: int, label: text }\n");
    let src = "import common::Filter;\nfn f(x: Filter) {\n    x.\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(src, "x.", 2),
    ));
    assert!(labels.contains(&"min_id".to_string()) && labels.contains(&"label".to_string()), "{labels:?}");
}

#[test]
#[ignore = "BUG: analyze_with_loader skips check_all_suites, so dot completion on a materialized struct inside a suite test never receives struct fields"]
fn completion_dot_on_materialized_struct_in_suite_test_end_to_end() {
    let proj = sqlite_project(
        "comp_mat_suite",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
struct Page {
    rows: rel { id: int },
    top: First<{ id: int }>,
}

query load_page() {
    Page {
        rows: schema::users.map(\\u -> { id: u.id }),
        top: schema::users.map(\\u -> { id: u.id }).first(),
    }
}

suite s {
    db d {
        users { { id: 1, name: \"ada\" } }
    }
    test t() using d {
        let page = load_page();
        page.
    }
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(src, "page.", 5),
    ));
    assert_eq!(labels.len(), 2, "expected only struct fields, got {labels:?}");
    assert!(labels.contains(&"rows".to_string()) && labels.contains(&"top".to_string()), "{labels:?}");
}

#[test]
fn completion_double_colon_and_general_scope() {
    let proj = TempProject::new("comp_cc");
    proj.write(
        "rpcql.toml",
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    proj.write(
        "schema.sql",
        "CREATE TABLE users (id BIGINT PRIMARY KEY);\nCREATE TABLE orders (id BIGINT PRIMARY KEY);\n",
    );
    let src = "\
import schema::*;

enum Dir { North, South }

fn f(before: int) {
    let _e = Dir::;
    let _t = schema::;
    let _g = before;
    let after = 99;
    after
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    // `schema::` inside an expression must NOT include `*`, only tables.
    let expr_schema = completion_labels(features::completion(doc, pos_of(src, "schema::;", 8)));
    assert!(expr_schema.contains(&"users".to_string()) && expr_schema.contains(&"orders".to_string()), "{expr_schema:?}");
    assert!(!expr_schema.contains(&"*".to_string()), "{expr_schema:?}");

    // `Dir::` lists enum variants.
    let enum_items = completion_labels(features::completion(doc, pos_of(src, "Dir::;", 5)));
    assert_eq!(enum_items, vec!["North", "South"]);

    // General completion includes `before`, wildcard-imported tables, postgres `uuid`, `cast`, `suite`, `First`, `One`,
    // and excludes `after` (declared later) and `North` (enum variant).
    let general = completion_labels(features::completion(doc, pos_of(src, "let _g =", 8)));
    for expected in ["before", "users", "orders", "uuid", "cast", "assert_eq", "suite", "First", "One"] {
        assert!(general.iter().any(|l| l == expected), "missing `{expected}`");
    }
    assert!(!general.iter().any(|l| l == "after"), "should not include later local");
    assert!(!general.iter().any(|l| l == "North"), "should not include enum variant");
}

#[test]
#[ignore = "BUG: `::` completion on enums only inspects doc.analysis.program.items, so imported enums yield general completion instead of variants"]
fn completion_double_colon_on_imported_enum() {
    let proj = sqlite_project("comp_imp_enum", "");
    proj.write("rpcql/common.rpcql", "enum Dir { North, South }\n");
    let src = "import common::Dir;\nfn f() {\n    Dir::\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let labels = completion_labels(features::completion(
        state.get(&uri).unwrap(),
        pos_of(src, "Dir::", 5),
    ));
    assert_eq!(labels, vec!["North", "South"]);
}

// Goto-definition

#[test]
fn goto_definition_ddl_tables_columns_and_same_file_symbols() {
    let ddl = "\
-- comment with CREATE TABLE fake (id INT);
/* block comment CREATE TABLE also_fake (id INT); */
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL,
    \"check\" INTEGER NOT NULL,
    CHECK (id > 0)
);
CREATE TABLE sessions (
    token TEXT PRIMARY KEY
);
";
    let proj = sqlite_project("goto_ddl", ddl);
    let schema_uri = path_to_uri(&proj.path("schema.sql")).unwrap();
    let src = "\
import schema::*;

type Email = text;
struct Account { addr: Email }
enum Kind { Admin, Guest }

fn wrap(addr: Email) -> Account {
    let _k = Kind::Admin;
    Account { addr }
}

query find_email() {
    let _s = sessions;
    users.filter(\\u -> u.email != \"\").map(\\u -> { e: u.email, c: u.check, t: cast(u.email, Email) })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));

    let goto = |needle: &str, off: usize| match features::goto_definition(doc, pos_of(src, needle, off)) {
        Some(GotoDefinitionResponse::Scalar(loc)) => loc,
        other => panic!("expected scalar goto_def at `{needle}`+{off}, got {other:?}"),
    };

    // DDL tables (skipping comments, handling IF NOT EXISTS, schema prefix, TEMPORARY).
    let loc_users = goto("users.filter", 2);
    assert_eq!(loc_users.uri, schema_uri);
    assert_eq!(loc_users.range.start.line, 2);

    let loc_sessions = goto("= sessions;", 4);
    assert_eq!(loc_sessions.uri, schema_uri);
    assert_eq!(loc_sessions.range.start.line, 8);

    // DDL columns via wildcard import, including quoted constraint-keyword column name.
    let loc_email = goto("u.email !=", 3);
    assert_eq!(loc_email.uri, schema_uri);
    assert_eq!(loc_email.range.start.line, 4);

    let loc_check = goto("u.check", 3);
    assert_eq!(loc_check.uri, schema_uri);
    assert_eq!(loc_check.range.start.line, 5);

    // Same-file symbols: type alias (including inside cast), struct, enum, variant, local, row param.
    assert_eq!(goto("-> Account", 4), Location { uri: uri.clone(), range: Range::new(Position::new(3, 7), Position::new(3, 14)) });
    assert_eq!(goto("addr: Email", 7).range.start.line, 2);
    assert_eq!(goto("cast(u.email, Email)", 15).range.start.line, 2);
    assert_eq!(goto("Kind::Admin", 8).range.start.line, 4);
    assert_eq!(goto("Account { addr }", 11).range.start.line, 6);
    assert_eq!(goto("u.email !=", 0).range.start.line, 13);
}

#[test]
fn goto_definition_postgres_schema_prefix_and_mariadb_backticks() {
    let pg = TempProject::new("goto_pg_ddl");
    pg.write("rpcql.toml", "dialect = \"postgres\"\nschema = \"schema.sql\"\n");
    let pg_schema = pg.write(
        "schema.sql",
        "CREATE TABLE public.accounts (id BIGINT PRIMARY KEY, handle TEXT NOT NULL);\n",
    );
    let pg_schema_uri = path_to_uri(&pg_schema).unwrap();
    let pg_src = "import schema::accounts;\nquery q() { accounts.map(\\a -> { h: a.handle }) }\n";
    let (state, uri) = open_single_doc(&pg, "rpcql/queries.rpcql", pg_src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));
    let Some(GotoDefinitionResponse::Scalar(loc)) =
        features::goto_definition(doc, pos_of(pg_src, "a.handle", 3))
    else {
        panic!("expected goto_def for postgres column");
    };
    assert_eq!(loc.uri, pg_schema_uri);
    assert_eq!(loc.range.start.line, 0);

    let maria = TempProject::new("goto_maria_ddl");
    maria.write("rpcql.toml", "dialect = \"mariadb\"\nschema = \"schema.sql\"\n");
    let maria_schema = maria.write(
        "schema.sql",
        "# hash comment\nCREATE TABLE `items` (\n  `id` BIGINT PRIMARY KEY,\n  `sku` VARCHAR(64) NOT NULL\n);\n",
    );
    let maria_schema_uri = path_to_uri(&maria_schema).unwrap();
    let maria_src = "import schema::items;\nquery q() { items.map(\\i -> { s: i.sku }) }\n";
    let (state, uri) = open_single_doc(&maria, "rpcql/queries.rpcql", maria_src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));
    let Some(GotoDefinitionResponse::Scalar(tloc)) =
        features::goto_definition(doc, pos_of(maria_src, "schema::items", 9))
    else {
        panic!("expected goto_def for mariadb table");
    };
    assert_eq!((tloc.uri, tloc.range.start.line), (maria_schema_uri.clone(), 1));
    let Some(GotoDefinitionResponse::Scalar(cloc)) =
        features::goto_definition(doc, pos_of(maria_src, "i.sku", 3))
    else {
        panic!("expected goto_def for mariadb column");
    };
    assert_eq!((cloc.uri, cloc.range.start.line), (maria_schema_uri, 3));
}

#[test]
#[ignore = "BUG: goto_definition resolves Column owner via imported_table_names(), which ignores direct schema::table references without `import`"]
fn goto_definition_ddl_column_without_explicit_import() {
    let proj = sqlite_project(
        "goto_col_no_imp",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);\n",
    );
    let schema_uri = path_to_uri(&proj.path("schema.sql")).unwrap();
    let src = "query q() { schema::users.filter(\\u -> u.email != \"\").map(\\u -> { id: u.id }) }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());

    let Some(GotoDefinitionResponse::Scalar(loc)) =
        features::goto_definition(doc, pos_of(src, "u.email", 3))
    else {
        panic!("expected goto_definition on u.email to jump to schema.sql");
    };
    assert_eq!(loc.uri, schema_uri);
}

#[test]
#[ignore = "BUG: checker leaves Column.owner = None and goto_definition returns None whenever more than one imported table shares the column name"]
fn goto_definition_ddl_column_ambiguous_across_imported_tables() {
    let proj = sqlite_project(
        "goto_col_ambig",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\nCREATE TABLE orders (id INTEGER PRIMARY KEY);\n",
    );
    let schema_uri = path_to_uri(&proj.path("schema.sql")).unwrap();
    let src = "import schema::users;\nimport schema::orders;\nquery q() { orders.filter(\\o -> o.id == 1).map(\\o -> { id: o.id }) }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());

    let Some(GotoDefinitionResponse::Scalar(loc)) =
        features::goto_definition(doc, pos_of(src, "o.id ==", 2))
    else {
        panic!("expected goto_definition on o.id to jump to orders.id");
    };
    assert_eq!(loc.uri, schema_uri);
    assert_eq!(loc.range.start.line, 1);
}

#[test]
fn goto_definition_cross_file_symbols_and_aliases() {
    let proj = sqlite_project(
        "goto_xfile",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let common_src = "\
type UserId = int;
struct Filter {
    min_id: UserId,
}
enum Status {
    Active,
}
fn bump(n: int) -> int { n + 1 }
query list_all() { schema::users.map(\\u -> { id: u.id }) }
modify add_one() { schema::users.insert({}) }
";
    let deep_src = "fn ping() -> int { 1 }\n";
    let app_src = "\
import common::UserId;
import common::Filter as UserFilter;
import common::Status;
import common::bump as inc;
import common::list_all;
import common::add_one;
import sub::deep::ping;

fn run(f: UserFilter) -> UserId {
    let _s = Status::Active;
    let _p = ping();
    inc(f.min_id)
}
";
    let common_uri = path_to_uri(&proj.write("rpcql/common.rpcql", common_src)).unwrap();
    let deep_uri = path_to_uri(&proj.write("rpcql/sub/deep.rpcql", deep_src)).unwrap();
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", app_src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));

    let goto = |needle: &str, off: usize| match features::goto_definition(doc, pos_of(app_src, needle, off)) {
        Some(GotoDefinitionResponse::Scalar(loc)) => loc,
        other => panic!("expected scalar goto_def at `{needle}`+{off}, got {other:?}"),
    };

    assert_eq!((goto("common::UserId", 9).uri, goto("common::UserId", 9).range.start.line), (common_uri.clone(), 0));
    assert_eq!(goto("-> UserId", 4).range.start.line, 0);
    assert_eq!(goto("common::Filter", 9).range.start.line, 1);
    assert_eq!(goto("f: UserFilter", 4).range.start.line, 1);
    assert_eq!(goto("f.min_id", 3).range.start.line, 2);
    assert_eq!(goto("Status::Active", 9).range.start.line, 5);
    assert_eq!(goto("common::bump", 9).range.start.line, 7);
    assert_eq!(goto("inc(f.min_id)", 1).range.start.line, 7);
    assert_eq!(goto("common::list_all", 9).range.start.line, 8);
    assert_eq!(goto("common::add_one", 9).range.start.line, 9);
    assert_eq!((goto("ping()", 1).uri, goto("ping()", 1).range.start.line), (deep_uri, 0));
}

#[test]
#[ignore = "BUG: goto_definition reads cross-file targets via fs::read_to_string instead of WorldState overlays, returning stale line numbers for edited files and None for unsaved files"]
fn goto_definition_cross_file_uses_unsaved_overlay() {
    let proj = sqlite_project("goto_overlay", "");
    let common_path = proj.write("rpcql/common.rpcql", "fn bump(n: int) -> int { n + 1 }\n");
    let app_path = proj.write("rpcql/queries.rpcql", "fn run() -> int { common::bump(1) }\n");
    let common_uri = path_to_uri(&common_path).unwrap();
    let app_uri = path_to_uri(&app_path).unwrap();

    let mut state = WorldState::new();
    let _ = state.open_doc(
        common_uri.clone(),
        1,
        "\n\n\n\n\nfn bump(n: int) -> int { n + 1 }\n".to_string(),
    );
    let _ = state.open_doc(app_uri.clone(), 1, "fn run() -> int { common::bump(1) }\n".to_string());

    let Some(GotoDefinitionResponse::Scalar(loc)) =
        features::goto_definition(state.get(&app_uri).unwrap(), Position::new(0, 27))
    else {
        panic!("expected goto_definition");
    };
    assert_eq!(loc.uri, common_uri);
    assert_eq!(loc.range.start.line, 5);
}

// Document symbols and folding ranges

#[test]
fn document_symbols_all_items_suite_tree_and_folding_ranges() {
    let proj = sqlite_project(
        "doc_syms",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
import schema::users;
import schema::*;
import common::Filter;
import common::Filter as UF;

type Id = int;

struct User {
    id: Id,
    name: text,
}

enum Role {
    Admin,
    Guest(int),
    Custom { title: text },
}

fn helper(x: int) {
    x
}

query q() {
    users.map(\\u -> { id: u.id })
}

modify m() {
    users.insert({})
}

suite my_suite {
    import other::s::shared;
    db base {}
    db child from base {}
    test plain() {}
    test with_db() using child {}
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    let DocumentSymbolResponse::Nested(syms) = features::document_symbols(doc) else {
        panic!("expected nested document symbols");
    };
    assert_nested_ranges_valid(&syms);

    let names_and_kinds: Vec<(&str, SymbolKind)> =
        syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
    assert_eq!(
        names_and_kinds,
        vec![
            ("schema::users", SymbolKind::NAMESPACE),
            ("schema::*", SymbolKind::NAMESPACE),
            ("common::Filter", SymbolKind::NAMESPACE),
            ("common::Filter as UF", SymbolKind::NAMESPACE),
            ("Id", SymbolKind::TYPE_PARAMETER),
            ("User", SymbolKind::STRUCT),
            ("Role", SymbolKind::ENUM),
            ("helper", SymbolKind::FUNCTION),
            ("q", SymbolKind::METHOD),
            ("m", SymbolKind::EVENT),
            ("my_suite", SymbolKind::NAMESPACE),
        ]
    );

    let user_children: Vec<&str> = syms[5].children.as_ref().unwrap().iter().map(|c| c.name.as_str()).collect();
    assert_eq!(user_children, vec!["id", "name"]);

    let role_children: Vec<&str> = syms[6].children.as_ref().unwrap().iter().map(|c| c.name.as_str()).collect();
    assert_eq!(role_children, vec!["Admin", "Guest", "Custom"]);

    let suite_sym = &syms[10];
    assert_eq!(suite_sym.detail.as_deref(), Some("suite"));
    let suite_children: Vec<(&str, SymbolKind, Option<&str>)> = suite_sym
        .children
        .as_ref()
        .unwrap()
        .iter()
        .map(|c| (c.name.as_str(), c.kind, c.detail.as_deref()))
        .collect();
    assert_eq!(
        suite_children,
        vec![
            ("base", SymbolKind::OBJECT, Some("db")),
            ("child", SymbolKind::OBJECT, Some("db from base")),
            ("plain", SymbolKind::FUNCTION, None),
            ("with_db", SymbolKind::FUNCTION, Some("using child")),
        ]
    );

    // Folding ranges include multiline struct/enum/fn/query/modify/suite and exclude single-line `type Id`.
    let folds = features::folding_ranges(doc);
    assert!(folds.iter().all(|f| f.end_line > f.start_line));
    assert_eq!(folds.iter().filter(|f| f.kind == Some(FoldingRangeKind::Region)).count(), 6);
    assert!(!folds.iter().any(|f| f.start_line == 5));
}

#[test]
fn document_symbols_empty_file_and_single_line_no_folds() {
    let proj = sqlite_project("doc_syms_empty", "");
    let (state, uri) = open_single_doc(&proj, "rpcql/empty.rpcql", "");
    let DocumentSymbolResponse::Nested(syms) = features::document_symbols(state.get(&uri).unwrap()) else {
        panic!("expected nested");
    };
    assert!(syms.is_empty());

    let (state, uri) = open_single_doc(
        &proj,
        "rpcql/one_line.rpcql",
        "// c\n/* b */\nfn f() { 1 }\n",
    );
    assert!(features::folding_ranges(state.get(&uri).unwrap()).is_empty());

    // UTF-16 ranges and selection_range invariant when emoji precedes symbol on same line.
    let emoji_src = "/* 😀 */ fn after_emoji() { 1 }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/emoji.rpcql", emoji_src);
    let DocumentSymbolResponse::Nested(syms) = features::document_symbols(state.get(&uri).unwrap()) else {
        panic!("expected nested");
    };
    assert_eq!(syms.len(), 1);
    assert_nested_ranges_valid(&syms);
    // `/* 😀 */ ` is 9 UTF-16 units; `fn ` is 3 -> `after_emoji` starts at col 12.
    assert_eq!(syms[0].selection_range.start, Position::new(0, 12));
}

// Signature help

#[test]
fn signature_help_builtins_rel_mod_ops_dialect_and_user_fns() {
    let proj = sqlite_project(
        "sig_help",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
/// Add two numbers.
fn add(a: int, b: int) -> int { a + b }

fn mul(a: int, b: int) -> int { a * b }

fn caller() {
    let _1 = add(mul(1, 2), 3);
    let _2 = cast(1, text);
    let _3 = lower(\"A\");
    let _4 = 123;
}

query q() {
    schema::users.limit(10).lock_for_update(nowait)
}

modify m() {
    schema::users.insert({ name: \"a\" }).on_conflict(:id)
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    // Active parameter for outer `add` (first and second arg) and inner `mul` (second arg).
    let s0 = features::signature_help(doc, pos_of(src, "add(mul", 4)).unwrap();
    assert_eq!(s0.active_parameter, Some(0));
    assert!(s0.signatures[0].label.contains("fn add(a: int, b: int) -> int"), "{s0:?}");
    assert_eq!(s0.signatures[0].parameters.as_ref().unwrap().len(), 2);
    assert_eq!(
        s0.signatures[0].documentation,
        Some(lsp_types::Documentation::String("Add two numbers.".to_string()))
    );

    let s_inner = features::signature_help(doc, pos_of(src, "mul(1, 2)", 7)).unwrap();
    assert_eq!(s_inner.active_parameter, Some(1));
    assert!(s_inner.signatures[0].label.contains("fn mul("));

    let s1 = features::signature_help(doc, pos_of(src, "mul(1, 2), 3", 11)).unwrap();
    assert_eq!(s1.active_parameter, Some(1));
    assert!(s1.signatures[0].label.contains("fn add("));

    // Builtin `cast`.
    let sc = features::signature_help(doc, pos_of(src, "cast(1, text)", 8)).unwrap();
    assert_eq!(sc.active_parameter, Some(1));
    assert!(sc.signatures[0].label.starts_with("cast("));

    // Dialect fn `lower`.
    let sl = features::signature_help(doc, pos_of(src, "lower(\"A\")", 6)).unwrap();
    assert!(sl.signatures[0].label.starts_with("fn lower("));

    // RelOp and ModOp.
    let slim = features::signature_help(doc, pos_of(src, ".limit(10)", 7)).unwrap();
    assert!(slim.signatures[0].label.starts_with("limit("));
    let slock = features::signature_help(doc, pos_of(src, ".lock_for_update(", 17)).unwrap();
    assert!(slock.signatures[0].label.starts_with("lock_for_update("));
    let soc = features::signature_help(doc, pos_of(src, ".on_conflict(:id)", 13)).unwrap();
    assert!(soc.signatures[0].label.starts_with("on_conflict("));

    // Top-level whitespace outside any block or call -> None.
    assert!(features::signature_help(doc, Position::new(0, 0)).is_none());
}

#[test]
#[ignore = "BUG: signature_help mixes (), [], {} in one signed depth counter and lets `{` make depth negative, so a cursor at statement level inside `fn caller() { ... }` matches `caller(`"]
fn signature_help_outside_call_inside_function_body_returns_none() {
    let proj = sqlite_project("sig_outside_fn", "");
    let src = "fn caller(x: int) -> int {\n    let _a = 123;\n    x\n}\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());
    let sig = features::signature_help(doc, pos_of(src, "123", 1));
    assert!(sig.is_none(), "unexpected signature help outside any call: {sig:?}");
}

#[test]
#[ignore = "BUG: extract_paren_params decrements depth on `>` inside callback arrows `->`, truncating parameter splitting and leaking `-> rel T` into the parameter label"]
fn signature_help_callback_arrow_does_not_corrupt_parameter_list() {
    let proj = sqlite_project(
        "sig_arrow",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\nCREATE TABLE orders (id INTEGER PRIMARY KEY);\n",
    );
    let src = "query q() { schema::users.inner_join(schema::orders, \\(l, r) -> l.id == r.id) }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    let sig = features::signature_help(doc, pos_of(src, ".inner_join(", 12)).unwrap();
    let params: Vec<String> = sig.signatures[0]
        .parameters
        .as_ref()
        .unwrap()
        .iter()
        .map(|p| match &p.label {
            lsp_types::ParameterLabel::Simple(s) => s.clone(),
            other => panic!("unexpected label {other:?}"),
        })
        .collect();
    assert_eq!(params.len(), 3, "got corrupted params: {params:?}");
    assert!(params.iter().all(|p| !p.contains("-> rel T")), "return type leaked: {params:?}");
}

#[test]
#[ignore = "BUG: signature_help computes callee_start via rfind(...) + 1, panicking on multibyte UTF-8 immediately preceding a callee"]
fn signature_help_multibyte_utf8_before_callee_does_not_panic() {
    let proj = sqlite_project("sig_utf8_panic", "");
    let src = "fn f() { €lower(\"a\") }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let _ = features::signature_help(doc, pos_of(src, "lower(", 6));
}

#[test]
#[ignore = "BUG: signature_help scans raw bytes backward without skipping string literals, counting commas inside strings as parameter separators"]
fn signature_help_ignores_commas_and_parens_inside_strings() {
    let proj = sqlite_project("sig_strings", "");
    let src = "fn pair(a: text, b: text) {}\nfn f() { pair(\"a, b, c\", \"x\"); pair(\"(\", \"y\"); }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();

    let s_comma = features::signature_help(doc, pos_of(src, "\"x\"", 0)).unwrap();
    assert_eq!(s_comma.active_parameter, Some(1), "comma inside string miscounted");

    let s_paren = features::signature_help(doc, pos_of(src, "\"y\"", 0));
    assert!(s_paren.is_some(), "paren inside string broke call lookup");
}

#[test]
#[ignore = "BUG: signature_help only searches doc.analysis.semantics.definitions, returning None for cross-file functions"]
fn signature_help_cross_file_function() {
    let proj = sqlite_project("sig_xfile", "");
    proj.write("rpcql/common.rpcql", "fn add(a: int, b: int) -> int { a + b }\n");
    let src = "fn f() -> int { common::add(1, 2) }\n";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());

    let sig = features::signature_help(doc, pos_of(src, "add(1, 2)", 7));
    assert!(sig.is_some(), "expected signature help for cross-file fn");
}

// Inlay hints

#[test]
fn inlay_hints_returns_locals_callbacks_truncation_and_range_filter() {
    let proj = sqlite_project(
        "hints_core",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n\
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER NOT NULL);\n",
    );
    let src = "\
import schema::users;
import schema::orders;

fn annotated(x: int) -> int {
    let y: int = x;
    let _ = x;
    let z = y + 1;
    z
}

query trunc_and_join() {
    let four = users.map(\\u -> { a: u.id, b: u.id, c: u.id, d: u.id });
    let five = users.map(\\u -> { a: u.id, b: u.id, c: u.id, d: u.id, e: u.id });
    let _g = orders.group_by(:user_id, \\g -> { user_id: g.user_id, s: sum(g.total) });
    let _a = orders.aggregate(\\a -> { n: count() });
    let _j = users.inner_join(orders, \\(l, r) -> l.id == r.user_id, \\(l, r) -> { id: l.id, total: r.total });
    five
}

modify ins(name: text) {
    users.insert({ name: name })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(diags.is_empty(), "{diags:?}");

    let all = features::inlay_hints(doc, full_range());
    let labels = hint_labels(all.clone());

    // Annotated `fn annotated` gets NO return hint and NO hint on `y` or `_`; `z` gets `: int`.
    let line3: Vec<_> = all.iter().filter(|h| h.position.line == 3).collect();
    assert!(line3.is_empty(), "annotated fn should have no return hint: {line3:?}");
    let line4: Vec<_> = all.iter().filter(|h| h.position.line == 4).collect();
    assert!(line4.is_empty(), "annotated let should have no hint: {line4:?}");
    let line5: Vec<_> = all.iter().filter(|h| h.position.line == 5).collect();
    assert!(line5.is_empty(), "wildcard let should have no hint: {line5:?}");
    assert_eq!(hint_labels(features::inlay_hints(doc, Range::new(Position::new(6, 0), Position::new(6, 50)))), vec![": int"]);

    // 4-field record is not truncated; 5-field record inside `rel` is truncated with `... (+1)`.
    assert!(labels.iter().any(|l| l == ": rel {a: int, b: int, c: int, d: int}"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": rel { a: int, b: int, c: int, d: int, ... (+1) }"), "{labels:?}");

    // GroupBy, Aggregate, and tuple-pattern Join callback parameter hints.
    let g_pos = pos_of(src, "\\g ->", 2);
    assert!(all.iter().any(|h| h.position == g_pos), "missing group_by param hint: {all:?}");
    let a_pos = pos_of(src, "\\a ->", 2);
    assert!(all.iter().any(|h| h.position == a_pos), "missing aggregate param hint: {all:?}");
    let l_pos = pos_of(src, "\\(l, r) -> l.id", 3);
    let r_pos = pos_of(src, "\\(l, r) -> l.id", 6);
    assert!(all.iter().any(|h| h.position == l_pos), "missing join left hint");
    assert!(all.iter().any(|h| h.position == r_pos), "missing join right hint");

    // Modify return hint.
    assert!(labels.iter().any(|l| l == " -> mod int"), "{labels:?}");

    // Disjoint range returns empty.
    assert!(features::inlay_hints(doc, Range::new(Position::new(900, 0), Position::new(901, 0))).is_empty());
}

#[test]
fn inlay_hints_first_one_let_else_and_utf16_anchor() {
    let proj = sqlite_project(
        "hints_extra",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
/* 😀 */ fn f(x: Maybe<int>) {
    let v = x else { return 0; };
    v
}
query q_first() { schema::users.map(\\u -> { id: u.id }).first() }
query q_one() { schema::users.map(\\u -> { id: u.id }).one() }
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));

    let hints = features::inlay_hints(doc, full_range());
    // `/* 😀 */ fn f(x: Maybe<int>)` -> 28 UTF-16 code units.
    let fn_hint = hints.iter().find(|h| h.position.line == 0).expect("return hint on line 0");
    assert_eq!(fn_hint.position.character, pos_of(src, ") {", 1).character);
    assert!(matches!(&fn_hint.label, InlayHintLabel::String(s) if s == " -> int"), "{:?}", fn_hint.label);

    let labels = hint_labels(hints);
    assert!(labels.iter().any(|l| l == ": int"), "{labels:?}");
    assert!(labels.iter().any(|l| l == " -> First<{id: int}>"), "{labels:?}");
    assert!(labels.iter().any(|l| l == " -> One<{id: int}>"), "{labels:?}");
}

#[test]
#[ignore = "BUG: collect_hints_expr skips RelOpCall::Window and RelOpCall::OnConflict, emitting no inlay hints for their callback parameters"]
fn inlay_hints_window_and_on_conflict_callbacks() {
    let proj = sqlite_project(
        "hints_win_oc",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    let src = "\
import schema::users;

query win() {
    users.window(sort(:id asc), \\w -> { id: w.id, rn: row_number() })
}

modify upsert(id: int, name: text) {
    users.insert({ id: id, name: name }).on_conflict(:id, \\(existing, excluded) -> existing { name: excluded.name })
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    let diags = rpcql_lsp::state::diagnostics_for(doc);
    assert!(diags.is_empty(), "{diags:?}");

    let hints = features::inlay_hints(doc, full_range());
    assert!(hints.iter().any(|h| h.position == pos_of(src, "\\w ->", 2)), "missing window callback hint: {hints:?}");
    assert!(hints.iter().any(|h| h.position == pos_of(src, "\\(existing", 10)), "missing on_conflict existing hint: {hints:?}");
}

#[test]
#[ignore = "BUG: collect_hints_expr does not recurse into StructLit, TupleLit, or ListLit, dropping inlay hints inside composite query returns"]
fn inlay_hints_inside_tuple_and_struct_literals() {
    let proj = sqlite_project(
        "hints_comp",
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    );
    let src = "\
import schema::users;
struct Wrap { items: rel { id: int } }
query q() {
    (Wrap { items: users.map(\\u -> { id: u.id }) }, users.map(\\v -> { id: v.id }))
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty());

    let hints = features::inlay_hints(doc, full_range());
    assert!(hints.iter().any(|h| h.position == pos_of(src, "\\u ->", 2)), "missing hint inside StructLit");
    assert!(hints.iter().any(|h| h.position == pos_of(src, "\\v ->", 2)), "missing hint inside TupleLit");
}

// DialectKind resolution

#[test]
fn dialect_kind_resolve_builtin_variants_and_errors() {
    for name in ["sqlite", "postgres", "mysql", "mariadb", "mock"] {
        let d = DialectKind::resolve(name, None).unwrap_or_else(|e| panic!("failed for {name}: {e}"));
        assert_eq!(d.as_dialect().name(), name);
        assert_eq!(format!("{d:?}"), name);
    }

    let err = DialectKind::resolve("oracle", None).unwrap_err();
    assert!(err.contains("unknown dialect `oracle`"), "{err}");
    for expected in ["sqlite", "postgres", "mysql", "mariadb", "backend"] {
        assert!(err.contains(expected), "missing `{expected}` in {err}");
    }

    assert!(DialectKind::resolve("MariaDB", None).is_err());
    assert!(DialectKind::resolve("", None).is_err());

    // Nonexistent external backend binary returns Err rather than panicking.
    let ext_err = DialectKind::resolve("custom", Some(Path::new("/nonexistent/rpcql-backend-bin")));
    assert!(ext_err.is_err());

    // `analyze_with_loader` works on resolved `mariadb` dialect.
    let maria = DialectKind::resolve("mariadb", None).unwrap();
    let out = maria.analyze_with_loader(
        vec![],
        "fn f() -> int { 1 }\n",
        &rpcql_compiler::NoopModuleLoader,
        &Catalog::new(),
    );
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn dialect_mariadb_locking_hover_postgres_cast_and_mock_default() {
    // Capability rejections per dialect live in
    // `polish_ix_compiler_lsp_tests::dialect_capabilities_and_custom_ddl_types_across_pg_mysql_mariadb_sqlite`.
    // MariaDB: supports lock_for_update (with modifiers) and bare lock_for_share.
    let maria = TempProject::new("dialect_maria");
    maria.write(
        "rpcql.toml",
        "dialect = \"mariadb\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    maria.write(
        "schema.sql",
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(255) NOT NULL);\n",
    );
    let ok_src = "\
import schema::users;
query q1() { users.map(\\u -> { id: u.id }).lock_for_update(skip_locked) }
query q2() { users.map(\\u -> { id: u.id }).lock_for_share() }
";
    let (state, uri) = open_single_doc(&maria, "rpcql/queries.rpcql", ok_src);
    let doc = state.get(&uri).unwrap();
    assert_eq!(doc.dialect.as_dialect().name(), "mariadb");
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));

    // Hover on `lock_for_share` mentions `LOCK IN SHARE MODE` for MariaDB.
    let h = hover_text(features::hover(doc, pos_of(ok_src, ".lock_for_share(", 3))).unwrap();
    assert!(h.contains("LOCK IN SHARE MODE"), "{h}");

    // Postgres accepts `lock_for_share(nowait)` and `cast(..., uuid)`.
    let pg = TempProject::new("dialect_pg");
    pg.write("rpcql.toml", "dialect = \"postgres\"\nschema = \"schema.sql\"\n");
    pg.write("schema.sql", "CREATE TABLE users (id UUID PRIMARY KEY);\n");
    let pg_src = "\
import schema::users;
query q(raw: text) {
    users.filter(\\u -> u.id == cast(raw, uuid)).map(\\u -> { id: u.id }).lock_for_share(nowait)
}
";
    let (state, uri) = open_single_doc(&pg, "rpcql/queries.rpcql", pg_src);
    let doc = state.get(&uri).unwrap();
    assert_eq!(doc.dialect.as_dialect().name(), "postgres");
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));
    let hu = hover_text(features::hover(doc, pos_of(pg_src, "cast(raw, uuid)", 11))).unwrap();
    assert!(hu.contains("scalar uuid // postgres"), "{hu}");

    // Standalone file without `rpcql.toml` defaults to `mock`.
    let bare = TempProject::new("dialect_bare");
    let (state, uri) = open_single_doc(&bare, "lonely.rpcql", "fn f() { 1 }\n");
    assert_eq!(state.get(&uri).unwrap().dialect.as_dialect().name(), "mock");
}

// Utilities, highlights, and rename edge cases

#[test]
fn util_uri_path_roundtrip_and_ident_validation() {
    for raw in [
        "/tmp/simple/file.rpcql",
        "/tmp/with spaces/my file.rpcql",
        "/tmp/unicode/café_中文_😀.rpcql",
        "/tmp/punct/a+b#c?d%20e.rpcql",
    ] {
        let p = PathBuf::from(raw);
        let uri = path_to_uri(&p).unwrap_or_else(|| panic!("failed to encode {raw}"));
        assert_eq!(uri_to_path(&uri), Some(p));
    }

    // `localhost` authority.
    let lh: Uri = "file://localhost/tmp/test.rpcql".parse().unwrap();
    assert_eq!(uri_to_path(&lh), Some(PathBuf::from("/tmp/test.rpcql")));

    // Non-file and relative URIs return None.
    assert_eq!(uri_to_path(&"https://example.com/a".parse().unwrap()), None);
    assert_eq!(uri_to_path(&"untitled:1".parse().unwrap()), None);
    assert_eq!(uri_to_path(&"file://relative/path".parse().unwrap()), None);

    // Percent-encoded invalid UTF-8 decodes lossily without panicking.
    let bad_utf8: Uri = "file:///tmp/%FF%FE.rpcql".parse().unwrap();
    assert!(uri_to_path(&bad_utf8).is_some());

    // Lowercase hex percent encoding.
    let lower: Uri = "file:///tmp/a%20b.rpcql".parse().unwrap();
    assert_eq!(uri_to_path(&lower), Some(PathBuf::from("/tmp/a b.rpcql")));

    // `is_valid_ident`.
    for valid in ["x", "_x", "foo_123", "db", "test", "from", "using", "params", "seed", "Maybe", "List", "First", "One"] {
        assert!(is_valid_ident(valid), "expected `{valid}` valid");
    }
    for invalid in ["", "1abc", "a-b", "a b", "café", "query", "modify", "suite", "schema", "fn", "let", "unknown"] {
        assert!(!is_valid_ident(invalid), "expected `{invalid}` invalid");
    }

    // `ranges_overlap`.
    let r1 = Range::new(Position::new(1, 0), Position::new(1, 5));
    let r2 = Range::new(Position::new(1, 5), Position::new(1, 10));
    let r3 = Range::new(Position::new(1, 6), Position::new(1, 10));
    assert!(ranges_overlap(r1, r2));
    assert!(!ranges_overlap(r1, r3));
}

#[test]
fn document_highlight_write_read_and_rename_alias_rejections() {
    let proj = sqlite_project("hl_ren", "CREATE TABLE users (id INTEGER PRIMARY KEY);\n");
    proj.write("rpcql/common.rpcql", "struct Filter { min_id: int }\n");
    let src = "\
import common::Filter as UF;

fn f(x: int) -> int {
    let _u: UF = UF { min_id: x };
    let _c = cast(x, text);
    x + 1
}
";
    let (state, uri) = open_single_doc(&proj, "rpcql/queries.rpcql", src);
    let doc = state.get(&uri).unwrap();
    assert!(rpcql_lsp::state::diagnostics_for(doc).is_empty(), "{:?}", rpcql_lsp::state::diagnostics_for(doc));

    // Document highlight distinguishes WRITE on def and READ on uses.
    let hls = features::document_highlight(doc, pos_of(src, "x + 1", 0)).unwrap();
    let writes = hls.iter().filter(|h| h.kind == Some(DocumentHighlightKind::WRITE)).count();
    let reads = hls.iter().filter(|h| h.kind == Some(DocumentHighlightKind::READ)).count();
    assert_eq!((writes, reads), (1, 3), "{hls:?}");

    // `prepare_rename` and `rename` reject alias usage `UF` and builtin `cast`.
    assert!(features::prepare_rename(doc, pos_of(src, "_u: UF", 4)).is_none());
    let alias_err = features::rename(&state, doc, pos_of(src, "_u: UF", 4), "Other").unwrap_err();
    assert!(alias_err.contains("import alias"), "{alias_err}");

    assert!(features::prepare_rename(doc, pos_of(src, "cast(x", 1)).is_none());
    assert!(features::rename(&state, doc, pos_of(src, "cast(x", 1), "conv").is_err());

    // `rename` rejects invalid identifiers and returns `Ok(None)` on empty whitespace.
    for bad in ["", "1x", "a-b", "suite", "café"] {
        assert!(features::rename(&state, doc, pos_of(src, "x + 1", 0), bad).is_err());
    }
    assert_eq!(features::rename(&state, doc, Position::new(1, 0), "ok").unwrap(), None);

    // References on whitespace returns None; file-local `x` does not leak across files.
    assert!(features::references(&state, doc, Position::new(1, 0), true).is_none());
    proj.write("rpcql/other.rpcql", "fn g(x: int) -> int { x }\n");
    let refs = features::references(&state, doc, nth_pos_of(src, "x", 0, 0), true).unwrap();
    assert!(refs.iter().all(|r| r.uri == uri), "{refs:?}");
}

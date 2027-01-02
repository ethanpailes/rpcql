use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::notification::{
    DidChangeTextDocument, DidChangeWatchedFiles, DidOpenTextDocument, Exit, Notification as _,
    PublishDiagnostics,
};
use lsp_types::request::{
    Completion, DocumentHighlightRequest, DocumentSymbolRequest, FoldingRangeRequest,
    GotoDefinition, HoverRequest, InlayHintRequest, PrepareRenameRequest, References, Rename,
    SemanticTokensFullRequest, Shutdown, SignatureHelpRequest,
};
use lsp_types::{
    CompletionParams, CompletionResponse, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidOpenTextDocumentParams, DocumentHighlight, DocumentHighlightParams, DocumentSymbolParams,
    DocumentSymbolResponse, FileChangeType, FileEvent, FoldingRange, FoldingRangeParams,
    GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents, HoverParams, InlayHint,
    InlayHintParams, Location, MarkupContent, Position, PrepareRenameResponse,
    PublishDiagnosticsParams, Range, ReferenceContext, ReferenceParams, RenameParams,
    SemanticTokensParams, SemanticTokensResult, SignatureHelp, SignatureHelpParams,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentPositionParams, Uri, VersionedTextDocumentIdentifier, WorkspaceEdit,
};
use rpcql_lsp::util::path_to_uri;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempProject {
    dir: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpcql_lsp_test_{name}_{}_{n}", std::process::id()));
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

fn pos_of(src: &str, needle: &str, offset_in_needle: usize) -> Position {
    let byte = src.find(needle).unwrap_or_else(|| panic!("needle `{needle}` not found")) + offset_in_needle;
    let idx = rpcql_core::LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

fn send_req<R: lsp_types::request::Request>(
    client: &Connection,
    id: i32,
    params: R::Params,
) -> Result<R::Result, String> {
    let req = Request::new(RequestId::from(id), R::METHOD.to_string(), params);
    client.sender.send(Message::Request(req)).unwrap();
    loop {
        match client.receiver.recv().unwrap() {
            Message::Response(resp) if resp.id == RequestId::from(id) => {
                if let Some(err) = resp.error {
                    return Err(err.message);
                }
                let val = resp.result.unwrap_or(serde_json::Value::Null);
                return Ok(serde_json::from_value(val).unwrap());
            }
            Message::Notification(_) => continue,
            other => panic!("unexpected message: {other:?}"),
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

fn td_pos(uri: &Uri, position: Position) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position,
    }
}

#[test]
fn end_to_end_lsp_features_over_memory_connection() {
    let proj = TempProject::new("e2e");
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\n",
    );
    let schema_path = proj.write(
        "schema.sql",
        "CREATE TABLE users (\n    id INTEGER PRIMARY KEY,\n    name TEXT NOT NULL\n);\n",
    );
    let schema_uri = path_to_uri(&schema_path).unwrap();

    let src = "\
// Header comment
import schema::users;

/// Filter payload.
struct Filter {
    min_id: int,
}

enum SortDir {
    Asc,
    Desc,
}

/// Add one.
fn bump(val: int) {
    val + 1
}

/* Multi-line
   block comment */
query list_users(min_id: int) {
    let filter = Filter { min_id };
    let cut = bump(filter.min_id);
    users
        .filter(\\row -> row.id >= cut && lower(row.name) == \"a\")
        .map(\\row -> { id: row.id, name: row.name })
}
";
    let file_path = proj.write("rpcql/queries/users.rpcql", src);
    let uri = path_to_uri(&file_path).unwrap();

    let (server_conn, client_conn) = Connection::memory();
    let handle = thread::spawn(move || rpcql_lsp::run_loop(&server_conn).unwrap());

    // Open document and check zero diagnostics.
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidOpenTextDocument::METHOD.to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rpcql".to_string(),
                    version: 1,
                    text: src.to_string(),
                },
            },
        )))
        .unwrap();
    let diags = recv_diagnostics(&client_conn);
    assert!(diags.diagnostics.is_empty(), "diags: {:?}", diags.diagnostics);

    // Semantic tokens include keywords, comments, types, rel ops, etc.
    let sem: Option<SemanticTokensResult> = send_req::<SemanticTokensFullRequest>(
        &client_conn,
        1,
        SemanticTokensParams {
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        },
    )
    .unwrap();
    let SemanticTokensResult::Tokens(tokens) = sem.unwrap() else {
        panic!("expected full tokens");
    };
    assert!(tokens.data.len() > 25, "too few tokens: {}", tokens.data.len());

    // Hover on `bump` call shows inferred signature and doc comment.
    let hover: Option<Hover> = send_req::<HoverRequest>(
        &client_conn,
        2,
        HoverParams {
            text_document_position_params: td_pos(&uri, pos_of(src, "bump(filter", 1)),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap();
    let HoverContents::Markup(MarkupContent { value, .. }) = hover.unwrap().contents else {
        panic!("expected markdown hover");
    };
    assert!(value.contains("fn bump(val: int) -> int"), "{value}");
    assert!(value.contains("Add one."), "{value}");

    // Hover on `users` shows schema table columns.
    let thover: Option<Hover> = send_req::<HoverRequest>(
        &client_conn,
        3,
        HoverParams {
            text_document_position_params: td_pos(&uri, pos_of(src, "schema::users", 9)),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap();
    let HoverContents::Markup(MarkupContent { value: tval, .. }) = thover.unwrap().contents else {
        panic!("expected markdown hover");
    };
    assert!(tval.contains("table users"), "{tval}");
    assert!(tval.contains("name: text"), "{tval}");

    // Go to definition on `users` jumps into `schema.sql`.
    let def: Option<GotoDefinitionResponse> = send_req::<GotoDefinition>(
        &client_conn,
        4,
        GotoDefinitionParams {
            text_document_position_params: td_pos(&uri, pos_of(src, "schema::users", 9)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .unwrap();
    let GotoDefinitionResponse::Scalar(loc) = def.unwrap() else {
        panic!("expected scalar location");
    };
    assert_eq!(loc.uri, schema_uri);
    assert_eq!(loc.range.start.line, 0);

    // Go to definition on unambiguous column `row.name` jumps into `schema.sql` line 2.
    let cdef: Option<GotoDefinitionResponse> = send_req::<GotoDefinition>(
        &client_conn,
        5,
        GotoDefinitionParams {
            text_document_position_params: td_pos(&uri, pos_of(src, "row.name)", 5)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .unwrap();
    let GotoDefinitionResponse::Scalar(cloc) = cdef.unwrap() else {
        panic!("expected scalar location");
    };
    assert_eq!(cloc.uri, schema_uri);
    assert_eq!(cloc.range.start.line, 2);

    // Find references on `cut` (def + use inside qexpr).
    let refs: Option<Vec<Location>> = send_req::<References>(
        &client_conn,
        6,
        ReferenceParams {
            text_document_position: td_pos(&uri, pos_of(src, ">= cut", 4)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        },
    )
    .unwrap();
    assert_eq!(refs.unwrap().len(), 2);

    // Document highlight on `cut`.
    let hl: Option<Vec<DocumentHighlight>> = send_req::<DocumentHighlightRequest>(
        &client_conn,
        7,
        DocumentHighlightParams {
            text_document_position_params: td_pos(&uri, pos_of(src, ">= cut", 4)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(hl.unwrap().len(), 2);

    // Prepare rename rejects schema table `users`, accepts local `min_id`.
    let bad_prep: Option<PrepareRenameResponse> = send_req::<PrepareRenameRequest>(
        &client_conn,
        8,
        td_pos(&uri, pos_of(src, "schema::users", 9)),
    )
    .unwrap();
    assert!(bad_prep.is_none());

    let ok_prep: Option<PrepareRenameResponse> = send_req::<PrepareRenameRequest>(
        &client_conn,
        9,
        td_pos(&uri, pos_of(src, "list_users(min_id", 12)),
    )
    .unwrap();
    assert!(ok_prep.is_some());

    // Rename rejects keyword.
    let bad_ren = send_req::<Rename>(
        &client_conn,
        10,
        RenameParams {
            text_document_position: td_pos(&uri, pos_of(src, "list_users(min_id", 12)),
            new_name: "query".to_string(),
            work_done_progress_params: Default::default(),
        },
    );
    assert!(bad_ren.is_err());

    // Rename local `min_id` -> `floor_id` expands `Filter { min_id }` to `min_id: floor_id`.
    let ren: Option<WorkspaceEdit> = send_req::<Rename>(
        &client_conn,
        11,
        RenameParams {
            text_document_position: td_pos(&uri, pos_of(src, "list_users(min_id", 12)),
            new_name: "floor_id".to_string(),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap();
    let edits = ren.unwrap().changes.unwrap().remove(&uri).unwrap();
    assert!(edits.iter().any(|e| e.new_text == "min_id: floor_id"), "{edits:?}");
    assert!(edits.iter().any(|e| e.new_text == "floor_id"), "{edits:?}");

    // Rename struct field `Filter.min_id` -> `start_id` expands `Filter { min_id }` to `start_id: min_id`.
    let fren: Option<WorkspaceEdit> = send_req::<Rename>(
        &client_conn,
        12,
        RenameParams {
            text_document_position: td_pos(&uri, pos_of(src, "filter.min_id", 8)),
            new_name: "start_id".to_string(),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap();
    let fedits = fren.unwrap().changes.unwrap().remove(&uri).unwrap();
    assert!(fedits.iter().any(|e| e.new_text == "start_id: min_id"), "{fedits:?}");
    assert_eq!(fedits.len(), 3, "{fedits:?}");

    // Document symbols.
    let syms: Option<DocumentSymbolResponse> = send_req::<DocumentSymbolRequest>(
        &client_conn,
        13,
        DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .unwrap();
    let DocumentSymbolResponse::Nested(nested) = syms.unwrap() else {
        panic!("expected nested symbols");
    };
    assert_eq!(nested.len(), 5);

    // Folding ranges (multi-line struct, enum, fn, query, block comment).
    let folds: Option<Vec<FoldingRange>> = send_req::<FoldingRangeRequest>(
        &client_conn,
        14,
        FoldingRangeParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .unwrap();
    assert!(folds.unwrap().len() >= 5);

    // Inlay hints: `bump` return type, `list_users` return type, `filter`/`cut` locals, `row` lambda params.
    let hints: Option<Vec<InlayHint>> = send_req::<InlayHintRequest>(
        &client_conn,
        15,
        InlayHintParams {
            work_done_progress_params: Default::default(),
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(100, 0)),
        },
    )
    .unwrap();
    let labels: Vec<String> = hints
        .unwrap()
        .into_iter()
        .map(|h| match h.label {
            lsp_types::InlayHintLabel::String(s) => s,
            _ => String::new(),
        })
        .collect();
    assert!(labels.iter().any(|l| l == " -> int"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": Filter"), "{labels:?}");
    assert!(labels.iter().any(|l| l == ": int"), "{labels:?}");
    assert!(labels.iter().any(|l| l.contains("id: int")), "{labels:?}");

    // Signature help on `.filter(`.
    let sig: Option<SignatureHelp> = send_req::<SignatureHelpRequest>(
        &client_conn,
        16,
        SignatureHelpParams {
            context: None,
            text_document_position_params: td_pos(&uri, pos_of(src, ".filter(", 8)),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap();
    assert!(sig.unwrap().signatures[0].label.starts_with("filter("));

    // Completion after `row.` on edited doc.
    let edited = src.replace("row.id >= cut", "row. >= cut");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidChangeTextDocument::METHOD.to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: edited.clone(),
                }],
            },
        )))
        .unwrap();
    let _ = recv_diagnostics(&client_conn);

    let comp: Option<CompletionResponse> = send_req::<Completion>(
        &client_conn,
        17,
        CompletionParams {
            text_document_position: td_pos(&uri, pos_of(&edited, "row. >=", 4)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        },
    )
    .unwrap();
    let CompletionResponse::Array(items) = comp.unwrap() else {
        panic!("expected array");
    };
    let comp_labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert!(comp_labels.contains(&"id"), "{comp_labels:?}");
    assert!(comp_labels.contains(&"name"), "{comp_labels:?}");

    // Completion after `schema::`.
    let scomp: Option<CompletionResponse> = send_req::<Completion>(
        &client_conn,
        18,
        CompletionParams {
            text_document_position: td_pos(&uri, pos_of(&edited, "schema::", 8)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        },
    )
    .unwrap();
    let CompletionResponse::Array(sitems) = scomp.unwrap() else {
        panic!("expected array");
    };
    assert!(sitems.iter().any(|i| i.label == "users"));
    assert!(!sitems.iter().any(|i| i.label == "*"));

    // Restore valid source, then remove `name` column from `schema.sql` and notify watcher.
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidChangeTextDocument::METHOD.to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 3,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: src.to_string(),
                }],
            },
        )))
        .unwrap();
    assert!(recv_diagnostics(&client_conn).diagnostics.is_empty());

    proj.write("schema.sql", "CREATE TABLE users (id INTEGER PRIMARY KEY);\n");
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidChangeWatchedFiles::METHOD.to_string(),
            DidChangeWatchedFilesParams {
                changes: vec![FileEvent {
                    uri: schema_uri,
                    typ: FileChangeType::CHANGED,
                }],
            },
        )))
        .unwrap();
    let reloaded = recv_diagnostics(&client_conn);
    assert!(!reloaded.diagnostics.is_empty(), "expected error after dropping `name` column");

    // Clean shutdown + exit.
    let _: () = send_req::<Shutdown>(&client_conn, 99, ()).unwrap();
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            Exit::METHOD.to_string(),
            (),
        )))
        .unwrap();
    handle.join().unwrap();
}

#[test]
fn cross_file_references_and_rename_include_closed_files_and_respect_aliases() {
    let proj = TempProject::new("cross_file");
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    proj.write(
        "schema.sql",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );

    let common_src = "\
struct Filter {
    min_id: int,
}

fn bump(n: int) {
    n + 1
}

query list_filtered(filter: Filter) {
    let cut = bump(filter.min_id);
    schema::users.filter(\\u -> u.id >= cut).map(\\u -> { id: u.id })
}
";
    // Kept closed on disk during the test to verify disk scanning + overlay loading.
    let queries_src = "\
import common::Filter as UserFilter;
import common::list_filtered;

query wrapped(min_id: int) {
    let f = UserFilter { min_id };
    let cut = common::bump(f.min_id);
    schema::users.filter(\\u -> u.id >= cut).map(\\u -> { id: u.id, name: u.name })
}
";
    // Separate module with an identically named struct `Filter` (must NOT be touched).
    let other_src = "\
struct Filter {
    min_id: int,
}

fn make_other(min_id: int) {
    Filter { min_id }
}
";

    let common_path = proj.write("rpcql/common.rpcql", common_src);
    let queries_path = proj.write("rpcql/queries.rpcql", queries_src);
    let other_path = proj.write("rpcql/sub/other.rpcql", other_src);

    let common_uri = path_to_uri(&common_path).unwrap();
    let queries_uri = path_to_uri(&queries_path).unwrap();
    let other_uri = path_to_uri(&other_path).unwrap();

    let (server_conn, client_conn) = Connection::memory();
    let handle = thread::spawn(move || rpcql_lsp::run_loop(&server_conn).unwrap());

    // Open only `common.rpcql`.
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidOpenTextDocument::METHOD.to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: common_uri.clone(),
                    language_id: "rpcql".to_string(),
                    version: 1,
                    text: common_src.to_string(),
                },
            },
        )))
        .unwrap();
    let diags = recv_diagnostics(&client_conn);
    assert!(diags.diagnostics.is_empty(), "diags: {:?}", diags.diagnostics);

    // References to `bump` include `common.rpcql` (def + call) and closed `queries.rpcql` (call).
    let bump_refs: Vec<Location> = send_req::<References>(
        &client_conn,
        1,
        ReferenceParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "fn bump", 4)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        bump_refs.iter().filter(|l| l.uri == common_uri).count(),
        2,
        "{bump_refs:?}"
    );
    assert_eq!(
        bump_refs.iter().filter(|l| l.uri == queries_uri).count(),
        1,
        "{bump_refs:?}"
    );

    // Excluding declaration drops only the def in `common.rpcql`.
    let bump_refs_no_decl: Vec<Location> = send_req::<References>(
        &client_conn,
        2,
        ReferenceParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "fn bump", 4)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: false,
            },
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(bump_refs_no_decl.len(), 2, "{bump_refs_no_decl:?}");

    // Rename `common::Filter` -> `Criteria`: updates `common.rpcql` (def + param type)
    // and `import common::Filter as UserFilter;` in `queries.rpcql`, while leaving the local
    // alias `UserFilter` and unrelated `sub::other::Filter` untouched.
    let filter_edit: WorkspaceEdit = send_req::<Rename>(
        &client_conn,
        3,
        RenameParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "struct Filter", 8)),
            new_name: "Criteria".to_string(),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    let changes = filter_edit.changes.unwrap();
    assert_eq!(changes.get(&common_uri).map(Vec::len), Some(2), "{changes:?}");
    assert_eq!(changes.get(&queries_uri).map(Vec::len), Some(1), "{changes:?}");
    assert!(!changes.contains_key(&other_uri), "{changes:?}");

    // Rename `common::Filter.min_id` -> `lower_bound`: updates `common.rpcql`, expands
    // `UserFilter { min_id }` -> `UserFilter { lower_bound: min_id }` and updates `f.min_id`
    // in `queries.rpcql`, and leaves `sub::other::Filter.min_id` untouched.
    let field_edit: WorkspaceEdit = send_req::<Rename>(
        &client_conn,
        4,
        RenameParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "min_id: int", 2)),
            new_name: "lower_bound".to_string(),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    let fchanges = field_edit.changes.unwrap();
    assert_eq!(fchanges.get(&common_uri).map(Vec::len), Some(2), "{fchanges:?}");
    let q_edits = fchanges.get(&queries_uri).expect("expected edits in queries.rpcql");
    assert_eq!(q_edits.len(), 2, "{q_edits:?}");
    assert!(
        q_edits.iter().any(|e| e.new_text == "lower_bound: min_id"),
        "expected shorthand expansion, got {q_edits:?}"
    );
    assert!(
        q_edits.iter().any(|e| e.new_text == "lower_bound"),
        "expected field access rename, got {q_edits:?}"
    );
    assert!(!fchanges.contains_key(&other_uri), "{fchanges:?}");

    // Rename `list_filtered` (exported query) also updates `import common::list_filtered;`.
    let q_edit: WorkspaceEdit = send_req::<Rename>(
        &client_conn,
        5,
        RenameParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "query list_filtered", 7)),
            new_name: "fetch_filtered".to_string(),
            work_done_progress_params: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    let qchanges = q_edit.changes.unwrap();
    assert_eq!(qchanges.get(&common_uri).map(Vec::len), Some(1), "{qchanges:?}");
    assert_eq!(qchanges.get(&queries_uri).map(Vec::len), Some(1), "{qchanges:?}");

    // References on `schema::users` span both `common.rpcql` and closed `queries.rpcql`.
    let table_refs: Vec<Location> = send_req::<References>(
        &client_conn,
        6,
        ReferenceParams {
            text_document_position: td_pos(&common_uri, pos_of(common_src, "schema::users", 9)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(table_refs.len(), 2, "{table_refs:?}");

    let _: () = send_req::<Shutdown>(&client_conn, 99, ()).unwrap();
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            Exit::METHOD.to_string(),
            (),
        )))
        .unwrap();
    handle.join().unwrap();
}

#[test]
fn suite_contextual_keywords_are_highlighted_only_in_suite_positions() {
    let proj = TempProject::new("suite_kw");
    proj.write(
        "rpcql.toml",
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    proj.write(
        "schema.sql",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    proj.write(
        "rpcql/queries.rpcql",
        "query list_users() { schema::users.map(\\row -> { id: row.id, name: row.name }) }\n",
    );

    let src = "\
fn regular_identifiers() {
    let db = 1;
    let test = 2;
    let from = 3;
    let using = 4;
    let params = 5;
    db + test + from + using + params
}

suite example_suite {
    db seed {
        users { { id: 1, name: \"ada\" } }
    }

    db from {
        users { { id: 2, name: \"grace\" } }
    }

    db child from from {
        users { { id: 3, name: \"lin\" } }
    }

    test check_case(using: int, expected: Maybe<{ id: int }>) using child {
        let params = using;
        seed users { { id: 4, name: \"extra\" } };
        assert_eq(params, using);
    } params {
        \"one\": (1, unknown),
    }

    test second_case() {}
}
";
    let file_path = proj.write("rpcql/example_test.rpcql", src);
    let uri = path_to_uri(&file_path).unwrap();

    let (server_conn, client_conn) = Connection::memory();
    let handle = thread::spawn(move || rpcql_lsp::run_loop(&server_conn).unwrap());

    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            DidOpenTextDocument::METHOD.to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "rpcql".to_string(),
                    version: 1,
                    text: src.to_string(),
                },
            },
        )))
        .unwrap();
    let _ = recv_diagnostics(&client_conn);

    let sem: Option<SemanticTokensResult> = send_req::<SemanticTokensFullRequest>(
        &client_conn,
        1,
        SemanticTokensParams {
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            text_document: TextDocumentIdentifier { uri: uri.clone() },
        },
    )
    .unwrap();
    let SemanticTokensResult::Tokens(tokens) = sem.unwrap() else {
        panic!("expected full tokens");
    };

    let mut decoded: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut line = 0u32;
    let mut start = 0u32;
    for tok in &tokens.data {
        line += tok.delta_line;
        start = if tok.delta_line == 0 {
            start + tok.delta_start
        } else {
            tok.delta_start
        };
        decoded.push((line, start, tok.length, tok.token_type));
    }

    let is_keyword_at = |needle: &str, offset: usize| -> bool {
        let pos = pos_of(src, needle, offset);
        decoded
            .iter()
            .any(|&(l, s, _, tt)| l == pos.line && s == pos.character && tt == 0)
    };

    // Suite contextual keywords are highlighted as KEYWORD (token type 0).
    assert!(is_keyword_at("suite example_suite", 0));
    assert!(is_keyword_at("db seed", 0));
    assert!(is_keyword_at("db from", 0));
    assert!(is_keyword_at("db child from from", 0));
    assert!(is_keyword_at("db child from from", 9));
    assert!(is_keyword_at("test check_case", 0));
    assert!(is_keyword_at(") using child", 2));
    assert!(is_keyword_at("seed users {", 0));
    assert!(is_keyword_at("} params {", 2));
    assert!(is_keyword_at("test second_case", 0));

    // Identical names outside contextual keyword positions are not highlighted as KEYWORD.
    assert!(!is_keyword_at("let db = 1", 4));
    assert!(!is_keyword_at("let test = 2", 4));
    assert!(!is_keyword_at("let from = 3", 4));
    assert!(!is_keyword_at("let using = 4", 4));
    assert!(!is_keyword_at("let params = 5", 4));
    assert!(!is_keyword_at("db seed", 3));
    assert!(!is_keyword_at("db from", 3));
    assert!(!is_keyword_at("db child from from", 14));
    assert!(!is_keyword_at("check_case(using: int", 11));
    assert!(!is_keyword_at("let params = using", 4));

    let _: () = send_req::<Shutdown>(&client_conn, 99, ()).unwrap();
    client_conn
        .sender
        .send(Message::Notification(Notification::new(
            Exit::METHOD.to_string(),
            (),
        )))
        .unwrap();
    handle.join().unwrap();
}

use crate::features;
use crate::state::WorldState;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument, DidOpenTextDocument,
    DidSaveTextDocument, Notification as LspNotification, PublishDiagnostics,
};
use lsp_types::request::{
    Completion, DocumentHighlightRequest, DocumentSymbolRequest, FoldingRangeRequest,
    GotoDefinition, HoverRequest, InlayHintRequest, PrepareRenameRequest, References, Rename,
    Request as LspRequest, SemanticTokensFullRequest, SignatureHelpRequest,
};
use lsp_types::{
    CompletionOptions, Diagnostic, FoldingRangeProviderCapability, HoverProviderCapability, OneOf,
    PublishDiagnosticsParams, RenameOptions, SemanticTokensFullOptions, SemanticTokensOptions,
    SemanticTokensServerCapabilities, ServerCapabilities, SignatureHelpOptions,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
};
use std::error::Error;

pub fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec![".".to_string(), ":".to_string()]),
            ..CompletionOptions::default()
        }),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
            ..SignatureHelpOptions::default()
        }),
        semantic_tokens_provider: Some(
            SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                legend: features::semantic_tokens_legend(),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: Some(false),
                work_done_progress_options: Default::default(),
            }),
        ),
        ..ServerCapabilities::default()
    }
}

pub fn run_loop(connection: &Connection) -> Result<(), Box<dyn Error>> {
    let mut state = WorldState::new();
    for msg in &connection.receiver {
        match msg {
            Message::Request(req) => {
                if connection.handle_shutdown(&req)? {
                    return Ok(());
                }
                let resp = dispatch_request(&state, req);
                connection.sender.send(Message::Response(resp))?;
            }
            Message::Notification(notif) => {
                let updates = dispatch_notification(&mut state, notif);
                for (uri, diagnostics) in updates {
                    publish_diagnostics(connection, uri, diagnostics)?;
                }
            }
            Message::Response(_) => {}
        }
    }
    Ok(())
}

fn publish_diagnostics(
    connection: &Connection,
    uri: Uri,
    diagnostics: Vec<Diagnostic>,
) -> Result<(), Box<dyn Error>> {
    let params = PublishDiagnosticsParams {
        uri,
        diagnostics,
        version: None,
    };
    let notif = Notification::new(PublishDiagnostics::METHOD.to_string(), params);
    connection.sender.send(Message::Notification(notif))?;
    Ok(())
}

fn dispatch_notification(state: &mut WorldState, notif: Notification) -> Vec<(Uri, Vec<Diagnostic>)> {
    match notif.method.as_str() {
        DidOpenTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(notif.params)
            {
                let td = params.text_document;
                return state.open_doc(td.uri, td.version, td.text);
            }
        }
        DidChangeTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidChangeTextDocumentParams>(notif.params)
            {
                if let Some(change) = params.content_changes.into_iter().last() {
                    return state.update_doc(
                        &params.text_document.uri,
                        params.text_document.version,
                        change.text,
                    );
                }
            }
        }
        DidSaveTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidSaveTextDocumentParams>(notif.params)
            {
                return state.save_doc(&params.text_document.uri);
            }
        }
        DidCloseTextDocument::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(notif.params)
            {
                return state.close_doc(&params.text_document.uri);
            }
        }
        DidChangeWatchedFiles::METHOD => {
            if let Ok(params) =
                serde_json::from_value::<lsp_types::DidChangeWatchedFilesParams>(notif.params)
            {
                let uris: Vec<Uri> = params.changes.into_iter().map(|c| c.uri).collect();
                return state.on_watched_files_changed(&uris);
            }
        }
        _ => {}
    }
    Vec::new()
}

fn ok_resp<T: serde::Serialize>(id: RequestId, value: T) -> Response {
    Response {
        id,
        result: Some(serde_json::to_value(value).expect("LSP response serialization is infallible")),
        error: None,
    }
}

fn err_resp(id: RequestId, code: ErrorCode, message: String) -> Response {
    Response::new_err(id, code as i32, message)
}

fn dispatch_request(state: &WorldState, req: Request) -> Response {
    let req_id = req.id.clone();
    let req = match req.extract::<lsp_types::HoverParams>(HoverRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position_params.text_document.uri)
                .and_then(|d| features::hover(d, p.text_document_position_params.position));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::GotoDefinitionParams>(GotoDefinition::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position_params.text_document.uri)
                .and_then(|d| features::goto_definition(d, p.text_document_position_params.position));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::ReferenceParams>(References::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position.text_document.uri)
                .and_then(|d| {
                    features::references(
                        state,
                        d,
                        p.text_document_position.position,
                        p.context.include_declaration,
                    )
                });
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::DocumentHighlightParams>(DocumentHighlightRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position_params.text_document.uri)
                .and_then(|d| {
                    features::document_highlight(d, p.text_document_position_params.position)
                });
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::TextDocumentPositionParams>(PrepareRenameRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document.uri)
                .and_then(|d| features::prepare_rename(d, p.position));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::RenameParams>(Rename::METHOD) {
        Ok((id, p)) => {
            let Some(doc) = state.get(&p.text_document_position.text_document.uri) else {
                return ok_resp(id, Option::<lsp_types::WorkspaceEdit>::None);
            };
            return match features::rename(
                state,
                doc,
                p.text_document_position.position,
                &p.new_name,
            ) {
                Ok(edit) => ok_resp(id, edit),
                Err(msg) => err_resp(id, ErrorCode::InvalidParams, msg),
            };
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::DocumentSymbolParams>(DocumentSymbolRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document.uri)
                .map(features::document_symbols);
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::SemanticTokensParams>(SemanticTokensFullRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document.uri)
                .map(features::semantic_tokens_full);
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::CompletionParams>(Completion::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position.text_document.uri)
                .and_then(|d| features::completion(d, p.text_document_position.position));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::SignatureHelpParams>(SignatureHelpRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document_position_params.text_document.uri)
                .and_then(|d| features::signature_help(d, p.text_document_position_params.position));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::FoldingRangeParams>(FoldingRangeRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document.uri)
                .map(features::folding_ranges);
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };
    let req = match req.extract::<lsp_types::InlayHintParams>(InlayHintRequest::METHOD) {
        Ok((id, p)) => {
            let res = state
                .get(&p.text_document.uri)
                .map(|d| features::inlay_hints(d, p.range));
            return ok_resp(id, res);
        }
        Err(err) => match unwrap_extract(err, &req_id) {
            Ok(r) => r,
            Err(resp) => return resp,
        },
    };

    err_resp(
        req.id,
        ErrorCode::MethodNotFound,
        format!("unsupported method `{}`", req.method),
    )
}

fn unwrap_extract(
    err: lsp_server::ExtractError<Request>,
    id: &RequestId,
) -> Result<Request, Response> {
    match err {
        lsp_server::ExtractError::MethodMismatch(req) => Ok(req),
        lsp_server::ExtractError::JsonError { method, error } => Err(Response::new_err(
            id.clone(),
            ErrorCode::InvalidParams as i32,
            format!("invalid params for `{method}`: {error}"),
        )),
    }
}

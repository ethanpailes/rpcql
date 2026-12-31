//! Minimal in-process RPC status and dispatch types (no network or gRPC dependencies).

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusCode {
    Ok,
    InvalidArgument,
    NotFound,
    FailedPrecondition,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub code: StatusCode,
    pub message: String,
}

impl Status {
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self { code: StatusCode::InvalidArgument, message: message.into() }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self { code: StatusCode::NotFound, message: message.into() }
    }

    pub fn failed_precondition(message: impl Into<String>) -> Self {
        Self { code: StatusCode::FailedPrecondition, message: message.into() }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self { code: StatusCode::Internal, message: message.into() }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}: {}", self.code, self.message)
    }
}

pub struct RpcContext {
    pub request_id: String,
}

pub type RpcResult<T> = Result<T, Status>;

pub fn call_rpc<T>(
    request_id: &str,
    method: &str,
    invoke: impl FnOnce(&RpcContext) -> RpcResult<T>,
    summarize: impl FnOnce(&T) -> String,
) -> Option<T> {
    let ctx = RpcContext { request_id: request_id.to_string() };
    match invoke(&ctx) {
        Ok(response) => {
            println!("[{}] {method} -> {:?} | {}", ctx.request_id, StatusCode::Ok, summarize(&response));
            Some(response)
        }
        Err(status) => {
            println!("[{}] {method} -> {status}", ctx.request_id);
            None
        }
    }
}

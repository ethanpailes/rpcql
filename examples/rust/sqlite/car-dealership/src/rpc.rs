//! Minimal in-process RPC status and dispatch types (no network or gRPC dependencies).

use std::any::Any;
use std::collections::HashMap;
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

impl RpcContext {
    pub fn new(request_id: impl Into<String>) -> Self {
        Self { request_id: request_id.into() }
    }
}

pub type RpcResult<T> = Result<T, Status>;

type BoxedHandler<Db> =
    Box<dyn Fn(&mut Db, &RpcContext, Box<dyn Any>) -> RpcResult<Box<dyn Any>>>;

pub struct RpcServer<Db> {
    handlers: HashMap<&'static str, BoxedHandler<Db>>,
}

impl<Db> RpcServer<Db> {
    pub fn new() -> Self {
        Self { handlers: HashMap::new() }
    }

    pub fn register<Req: 'static, Resp: 'static, F>(&mut self, method: &'static str, handler: F)
    where
        F: Fn(&mut Db, &RpcContext, Req) -> RpcResult<Resp> + 'static,
    {
        self.handlers.insert(
            method,
            Box::new(move |db, ctx, raw_req| {
                let request = *raw_req.downcast::<Req>().map_err(|_| {
                    Status::invalid_argument(format!("unexpected request type for {method}"))
                })?;
                let response = handler(db, ctx, request)?;
                Ok(Box::new(response))
            }),
        );
    }

    pub fn call<Req: 'static, Resp: 'static>(
        &self,
        db: &mut Db,
        ctx: &RpcContext,
        method: &'static str,
        req: Req,
    ) -> RpcResult<Resp> {
        let handler = self
            .handlers
            .get(method)
            .ok_or_else(|| Status::not_found(format!("unknown RPC method {method}")))?;
        let raw_resp = handler(db, ctx, Box::new(req))?;
        raw_resp
            .downcast::<Resp>()
            .map(|boxed| *boxed)
            .map_err(|_| Status::internal(format!("unexpected response type for {method}")))
    }
}

pub fn log_result<T>(
    ctx: &RpcContext,
    label: &str,
    result: RpcResult<T>,
    summarize: impl FnOnce(&T) -> String,
) -> Option<T> {
    match result {
        Ok(response) => {
            println!("[{}] {label} -> {:?} | {}", ctx.request_id, StatusCode::Ok, summarize(&response));
            Some(response)
        }
        Err(status) => {
            println!("[{}] {label} -> {status}", ctx.request_id);
            None
        }
    }
}

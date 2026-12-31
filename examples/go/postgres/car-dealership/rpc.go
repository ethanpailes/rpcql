package main

import (
	"context"
	"errors"
	"fmt"
)

type StatusCode string

const (
	CodeOK                 StatusCode = "OK"
	CodeInvalidArgument    StatusCode = "INVALID_ARGUMENT"
	CodeNotFound           StatusCode = "NOT_FOUND"
	CodeFailedPrecondition StatusCode = "FAILED_PRECONDITION"
	CodeInternal           StatusCode = "INTERNAL"
)

type StatusError struct {
	Code    StatusCode
	Message string
}

func (statusErr *StatusError) Error() string {
	return fmt.Sprintf("%s: %s", statusErr.Code, statusErr.Message)
}

func NewStatusError(code StatusCode, message string) error {
	return &StatusError{Code: code, Message: message}
}

type Context struct {
	context.Context
	RequestID string
}

func NewRPCContext(parent context.Context, requestID string) Context {
	return Context{Context: parent, RequestID: requestID}
}

type Server[State any] struct {
	state    State
	handlers map[string]func(Context, State, any) (any, error)
}

func NewServer[State any](state State) *Server[State] {
	return &Server[State]{
		state:    state,
		handlers: make(map[string]func(Context, State, any) (any, error)),
	}
}

func Handle[State, Req, Resp any](server *Server[State], method string, handler func(Context, State, Req) (Resp, error)) {
	server.handlers[method] = func(rpcCtx Context, state State, rawReq any) (any, error) {
		var req Req
		if rawReq != nil {
			typedReq, ok := rawReq.(Req)
			if !ok {
				return nil, NewStatusError(CodeInternal, fmt.Sprintf("%s: invalid request type %T", method, rawReq))
			}
			req = typedReq
		}
		return handler(rpcCtx, state, req)
	}
}

func Call[Resp, State, Req any](server *Server[State], rpcCtx Context, method string, req Req) (Resp, StatusCode, error) {
	var zero Resp
	handler, ok := server.handlers[method]
	if !ok {
		return zero, CodeNotFound, NewStatusError(CodeNotFound, fmt.Sprintf("unknown method %q", method))
	}
	rawResp, err := handler(rpcCtx, server.state, req)
	if err != nil {
		var statusErr *StatusError
		if errors.As(err, &statusErr) {
			return zero, statusErr.Code, statusErr
		}
		return zero, CodeInternal, NewStatusError(CodeInternal, fmt.Sprintf("%s: %v", method, err))
	}
	if rawResp == nil {
		return zero, CodeOK, nil
	}
	resp, ok := rawResp.(Resp)
	if !ok {
		return zero, CodeInternal, NewStatusError(CodeInternal, fmt.Sprintf("%s: invalid response type %T", method, rawResp))
	}
	return resp, CodeOK, nil
}
